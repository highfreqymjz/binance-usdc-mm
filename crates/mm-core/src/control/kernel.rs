//! The review kernel (final design §7, K3): the joint law of one review
//! step from a committed cut.
//!
//! This is the inventory review's public first-arrival law. It is not by
//! itself the complete Core market/economic successor law: the public price
//! response is not an Official Mark path, and the rows do not contain a full
//! next-book transition. The joint economic producer must preserve those
//! unidentified supports until actual conditioned evidence is available.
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
pub(crate) mod joint_fill;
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
    /// Conditional BBO price response of the market law (K1), when
    /// published. This is not an Official Mark transition law.
    pub price_response: Option<&'a crate::joint::response::PriceResponse>,
    /// Identity of the evidence publication that produced `price_response`.
    /// It binds the representative anchor to that response even when Hawkes
    /// parameters are unchanged. It does not identify an Official Mark path.
    pub price_response_version_sha256: Option<&'a str>,
    /// Hawkes potential at the reference memory used by the published
    /// inventory values. Live reads this from the matching queue law rather
    /// than solving the representative memory in the decision path.
    pub representative_potential_ticks: Option<f64>,
}

/// Shared strata for prediction and prospective execution evidence.
pub const ARRIVAL_BOUNDARIES_NS: [u64; 6] = [
    1_000_000,
    5_000_000,
    20_000_000,
    100_000_000,
    500_000_000,
    2_000_000_000,
];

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
    /// Outward enclosure of the source mass before any Live normalization.
    pub probability_bounds: Interval,
    pub elapsed_seconds: f64,
    /// Outward enclosure of the source's conditional first arrival time.
    pub elapsed_seconds_bounds: Interval,
    /// Outward enclosure of the unconditional first time moment for this row.
    pub time_moment_bounds: Interval,
    /// Outward enclosure of the source's conditional carried price response.
    pub carried_ticks_bounds: Interval,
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
    rows: std::sync::Arc<[StepRow]>,
    kernel: InventoryReviewKernel,
    market_parameters_sha256: String,
    representative_potential_ticks: Option<f64>,
    touch: Touch,
    money_per_lot_tick: f64,
    mark_variation: super::mark_risk::MarkVariation,
    /// The queue service law of this review and its solved continuation,
    /// built once: the reference cycles are valued with it and the same law
    /// is published for the live decision (#407 K5/K6).
    queue_law: Option<std::sync::Arc<QueueServiceLaw>>,
    /// Rejection support of a new Post at the frozen execution and market cut.
    post_rejection: Option<super::fill::PostRejectionSupport>,
    pub(crate) reference_cancel: [Option<ReferenceCancelFlights>; 2],
    entry_cohorts: std::sync::Arc<[super::model::EntryCohort]>,
}

/// Scored Wait rows from one reference solve. The public rows are immutable;
/// inventory-specific capital is checked independently for each lookup.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WaitLaw {
    pub point: (f64, f64),
    pub rate_bounds: Option<Interval>,
}

pub(crate) struct ReferenceWaitRows {
    rows: std::sync::Arc<[StepRow]>,
    mark_variation: super::mark_risk::MarkVariation,
    money_per_lot_tick: u64,
    constraints: super::reward::OperatingConstraints,
    first_lots: i64,
    values: Vec<((u64, u64, u64), WaitLaw)>,
}

impl ReferenceWaitRows {
    pub(crate) fn new(
        review: &InventoryReview,
        constraints: &super::reward::OperatingConstraints,
        first_lots: i64,
        count: usize,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        const MAX_BYTES: usize = 128 * 1024;
        let row_bytes = review.rows.len().saturating_mul(std::mem::size_of::<StepRow>());
        let value_bytes = count.saturating_mul(std::mem::size_of::<((u64, u64, u64), WaitLaw)>());
        if row_bytes.saturating_add(value_bytes) > MAX_BYTES {
            return Ok(None);
        }
        constraints.validate()?;
        if work.reserve_memory(value_bytes).is_err() {
            return Ok(None);
        }
        let mut values = Vec::new();
        if values.try_reserve_exact(count).is_err() {
            return Ok(None);
        }
        Ok(Some(Self {
            rows: review.rows.clone(),
            mark_variation: review.mark_variation,
            money_per_lot_tick: review.money_per_lot_tick.to_bits(),
            constraints: constraints.clone(),
            first_lots,
            values,
        }))
    }

    pub(crate) fn matches(
        &self,
        review: &InventoryReview,
        constraints: &super::reward::OperatingConstraints,
    ) -> bool {
        std::sync::Arc::ptr_eq(&self.rows, &review.rows)
            && self.mark_variation == review.mark_variation
            && self.money_per_lot_tick == review.money_per_lot_tick.to_bits()
            && self.constraints.running_risk.to_bits() == constraints.running_risk.to_bits()
            && self.constraints.resources.iter().map(|weight| weight.to_bits())
                .eq(constraints.resources.iter().map(|weight| weight.to_bits()))
    }

    pub(crate) fn get(&self, lots: i64, capital: f64, capital_bounds: Interval) -> Option<WaitLaw> {
        let index = usize::try_from(lots.checked_sub(self.first_lots)?).ok()?;
        let key = (capital.to_bits(), capital_bounds.lower.to_bits(), capital_bounds.upper.to_bits());
        self.values.get(index).filter(|(cached, _)| *cached == key).map(|(_, wait)| *wait)
    }

    pub(crate) fn push(&mut self, capital: f64, capital_bounds: Interval, wait: WaitLaw) {
        self.values.push((
            (capital.to_bits(), capital_bounds.lower.to_bits(), capital_bounds.upper.to_bits()),
            wait,
        ));
    }
}

/// The immutable public condition kernel shared by successive live cuts.
/// Its key contains every input that changes the Hawkes first-arrival law or
/// the conditional price response. Reward-only inputs such as Official Mark
/// variation stay on the review, so a risk refresh can reuse the same event
/// basis without rebuilding its integrals.
#[derive(Debug)]
pub(crate) struct PublicConditionKernel {
    market_parameters_sha256: String,
    price_response_version_sha256: Option<String>,
    touch: Touch,
    horizon_bits: u64,
    representative_potential_available: bool,
    memory_h: Vec<Vec<f64>>,
    features: Vec<f64>,
    shifts: ([f64; 2], [f64; 2]),
    rows: std::sync::Arc<[StepRow]>,
    kernel: InventoryReviewKernel,
}

impl PublicConditionKernel {
    fn from_review(input: &KernelInput<'_>, review: &InventoryReview) -> Self {
        Self {
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            price_response_version_sha256: input.price_response_version_sha256.map(str::to_owned),
            touch: input.touch.clone(),
            horizon_bits: input.horizon_seconds.to_bits(),
            representative_potential_available: input.representative_potential_ticks.is_some(),
            memory_h: input.memory_h.to_vec(),
            features: input.features.to_vec(),
            shifts: PointHazards::shift_law(input.execution).expect("review has point hazards"),
            rows: review.rows.clone(),
            kernel: review.kernel.clone(),
        }
    }

    fn same_basis(&self, input: &KernelInput<'_>) -> bool {
        self.market_parameters_sha256 == input.law.parameters_sha256
            && self.price_response_version_sha256.as_deref() == input.price_response_version_sha256
            && self.representative_potential_available == input.representative_potential_ticks.is_some()
            && self.memory_h.len() == input.memory_h.len()
            && self.memory_h.iter().zip(input.memory_h).all(|(old, new)| old.len() == new.len())
            && self.features == input.features
    }

    fn refresh(&mut self, input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<()> {
        let memory_changed = self.memory_h != input.memory_h;
        let shifts = PointHazards::shift_law(input.execution)
            .ok_or("Unknown: no covered touch-shift law for the public condition kernel")?;
        let shifts_changed = self.shifts != shifts;
        let touch_changed = self.touch.bid_ticks != input.touch.bid_ticks
            || self.touch.ask_ticks != input.touch.ask_ticks;
        let horizon_bits = input.horizon_seconds.to_bits();
        if !memory_changed
            && !shifts_changed
            && !touch_changed
            && self.touch.next_gap_ticks == input.touch.next_gap_ticks
            && self.horizon_bits == horizon_bits
        {
            return Ok(());
        }

        let mut kernel = if memory_changed || shifts_changed {
            self.kernel.with_condition(input, memory_changed, shifts, work)?
        } else {
            self.kernel.clone()
        };
        if touch_changed && !memory_changed {
            if let Some(prices) = kernel.point_prices.as_mut() {
                reserve_solver_items::<PointPrices>(work, 1)?;
                reserve_solver_items::<f64>(work, prices.carry_by_decay.len())?;
                std::sync::Arc::make_mut(prices).refresh_reference(&input.touch)?;
            }
        }
        if touch_changed
            || shifts.1 != self.shifts.1
            || self.touch.next_gap_ticks != input.touch.next_gap_ticks
            || self.horizon_bits != horizon_bits
            || !std::sync::Arc::ptr_eq(&self.kernel.point_cache, &kernel.point_cache)
        {
            let unchanged_prefix = !touch_changed
                && self.touch.next_gap_ticks == input.touch.next_gap_ticks
                && shifts.1 == self.shifts.1
                && std::sync::Arc::ptr_eq(&self.kernel.point_cache, &kernel.point_cache);
            let previous = unchanged_prefix.then_some((
                f64::from_bits(self.horizon_bits),
                self.rows.as_ref(),
            ));
            self.rows = kernel.review_rows(input, previous, work)?;
        }
        self.kernel = kernel;
        self.touch = input.touch.clone();
        self.horizon_bits = horizon_bits;
        self.shifts = shifts;
        if memory_changed {
            for (current, updated) in self.memory_h.iter_mut().zip(input.memory_h) {
                current.copy_from_slice(updated);
            }
        }
        Ok(())
    }

    fn review(&self, input: &KernelInput<'_>) -> InventoryReview {
        InventoryReview {
            rows: self.rows.clone(),
            kernel: self.kernel.clone(),
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            representative_potential_ticks: input.representative_potential_ticks,
            touch: input.touch.clone(),
            money_per_lot_tick: input.money_per_lot_tick,
            mark_variation: input.mark_variation,
            queue_law: None,
            post_rejection: None,
            reference_cancel: Default::default(),
            entry_cohorts: input
                .execution
                .queue_removal
                .as_ref()
                .map(|r| r.evidence.entry_cohorts.clone())
                .unwrap_or_default(),
        }
    }
}

/// Conditional on acceptance. The remaining probability can be assigned to
/// any nonnegative integer and coupled arbitrarily to the next public mark.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct EntryPosition {
    pub depth: i64,
    immediate_bits: u64,
    cohort: Option<usize>,
}

impl EntryPosition {
    pub(super) fn exact(self) -> Option<i64> {
        (f64::from_bits(self.immediate_bits) == 1.0).then_some(self.depth)
    }
}

impl InventoryReview {
    pub(super) fn entry_position(
        &self,
        clock: &super::fill::CommandClock<'_>,
        operation: super::model::CommandOperation,
        side: i8,
        price: i64,
        depth: i64,
        delayed_start: bool,
    ) -> EntryPosition {
        let known = if delayed_start {
            0.0
        } else {
            clock.immediate_entry_mass(operation)
        };
        let touch = if side > 0 {
            self.touch.bid_ticks
        } else {
            self.touch.ask_ticks
        };
        let key = (
            side,
            depth,
            (price - touch) * i64::from(side),
            operation == super::model::CommandOperation::Amend,
        );
        let cohort = if delayed_start {
            None
        } else {
            self.entry_cohorts
                .binary_search_by_key(&key, |c| (c.side, c.depth, c.offset_from_touch, c.amend))
                .ok()
        };
        EntryPosition {
            depth,
            immediate_bits: known.to_bits(),
            cohort,
        }
    }

    pub(super) fn entry_queue_belief(&self, entry: EntryPosition) -> Option<(super::execution::QueueBelief, i64)> {
        let cohort = self.entry_cohorts.get(entry.cohort?)?;
        if cohort.accepted == 0 || cohort.observed != cohort.accepted || cohort.bridge_mass.is_empty() {
            return None;
        }
        let observed_mass = cohort.bridge_mass.values().sum::<f64>();
        if !observed_mass.is_finite()
            || (observed_mass - cohort.observed as f64).abs() > 1e-9 * (cohort.observed as f64).max(1.0)
        {
            return None;
        }
        let atoms = cohort.bridge_mass.iter()
            .filter_map(|(&lots, &mass)| (mass > 0.0).then_some((lots, mass / observed_mass)))
            .collect();
        let belief = super::execution::QueueBelief::from_weighted_atoms(atoms).ok()?;
        let immediate = f64::from_bits(entry.immediate_bits);
        let at_cut_depth = belief.atoms().iter()
            .find(|&&(lots, _)| lots == entry.depth)
            .map_or(0.0, |&(_, mass)| mass);
        if at_cut_depth + 8.0 * f64::EPSILON < immediate {
            return None;
        }
        Some((belief, cohort.depth))
    }

    pub(super) fn entry_support_reason(
        &self,
        entry: EntryPosition,
        side: i8,
        price: i64,
    ) -> String {
        let known = f64::from_bits(entry.immediate_bits);
        let mut reason = format!(
            "Unknown: FIFO entry side={side} price={price} cut_depth={}, mass at cut depth >= {known}, remaining mass <= {} on [0,+inf) whole lots",
            entry.depth,
            1.0 - known
        );
        // On the known immediate share the two coupled orders coincide.
        use std::fmt::Write;
        let _ = write!(
            reason,
            ", unconditional joint fill/running TV due to entry at review end <= {}",
            (1.0 - known).clamp(0.0, 1.0)
        );
        if let Some(c) = entry
            .cohort
            .and_then(|i| self.entry_cohorts.get(i))
            .filter(|c| c.observed > 0)
        {
            let _ = write!(
                reason,
                ", K8 structural L2 bridge mean CDF at cut depth {:.6} over {}/{} accepted samples",
                c.bridge_mass
                    .range(..=entry.depth)
                    .map(|(_, p)| *p)
                    .sum::<f64>()
                    / c.observed as f64,
                c.observed,
                c.accepted
            );
        }
        reason
    }

    pub(crate) fn new(
        input: &KernelInput<'_>,
        operating_end_ns: u64,
        review_end_ns: u64,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if review_end_ns > operating_end_ns
            || review_end_ns
                .checked_sub(input.now_ns)
                .is_none_or(|duration| {
                    duration == 0 || duration as f64 / 1e9 != input.horizon_seconds
                })
        {
            return Err("inventory review deadline differs from its kernel horizon".into());
        }
        work.reserve(0)?;
        let (kernel, rows) = InventoryReviewKernel::new(input, work)?;
        Ok(Self {
            rows,
            kernel,
            market_parameters_sha256: input.law.parameters_sha256.clone(),
            representative_potential_ticks: input.representative_potential_ticks,
            touch: input.touch.clone(),
            money_per_lot_tick: input.money_per_lot_tick,
            mark_variation: input.mark_variation,
            queue_law: None,
            post_rejection: None,
            reference_cancel: Default::default(),
            entry_cohorts: input
                .execution
                .queue_removal
                .as_ref()
                .map(|r| r.evidence.entry_cohorts.clone())
                .unwrap_or_default(),
        })
    }

    /// Build a review from a persistent public condition kernel when all
    /// Hawkes and response dependencies are unchanged.
    pub(crate) fn live(
        input: &KernelInput<'_>,
        operating_end_ns: u64,
        review_end_ns: u64,
        cached: Option<&mut Option<PublicConditionKernel>>,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        if review_end_ns > operating_end_ns
            || review_end_ns
                .checked_sub(input.now_ns)
                .is_none_or(|duration| {
                    duration == 0 || duration as f64 / 1e9 != input.horizon_seconds
                })
        {
            return Err("inventory review deadline differs from its kernel horizon".into());
        }
        if let Some(cached) = cached {
            if let Some(previous) = cached
                .as_mut()
                .filter(|previous| previous.same_basis(input))
            {
                input.validate()?;
                work.reserve(0)?;
                previous.refresh(input, work)?;
                return Ok(previous.review(input));
            }
            let review = Self::new(input, operating_end_ns, review_end_ns, work)?;
            *cached = Some(PublicConditionKernel::from_review(input, &review));
            return Ok(review);
        }
        Self::new(input, operating_end_ns, review_end_ns, work)
    }

    /// The point law of waiting one review at `lots` of inventory with no
    /// order (#407 K4/K5): the expected scored reward and the expected
    /// seconds of the review's point rows. A row's reward is its point
    /// reward without fills (`PointRowReward`): the position's price change,
    /// its path risk u²q²·Var over the row and its margin over the row's
    /// time. Unknown where a row lacks its point law or point price: never
    /// an enclosure center.
    pub(crate) fn wait_law(
        &self,
        lots: i64,
        capital_money: f64,
        capital_money_bounds: Interval,
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<WaitLaw> {
        work.charge(self.rows.len())?;
        if !(capital_money.is_finite() && capital_money >= 0.0
            && capital_money_bounds.validate().is_ok()
            && capital_money_bounds.lower >= 0.0
            && capital_money_bounds.contains(capital_money))
        {
            return Err("invalid capital of an inventory waiting review".into());
        }
        let (mut mass, mut reward, mut seconds) = (0.0, 0.0, 0.0);
        let (mut reward_bounds, mut seconds_bounds) = (
            Some(Interval::point(0.0)),
            Some(Interval::point(0.0)),
        );
        for row in self.rows.iter() {
            let point = row.point;
            let value = PointRowReward::of_review(self, row, lots, capital_money)
                .ok_or("Unknown: the waiting review lacks its point reward")?
                .reward();
            let score = super::inventory::point_score(constraints, &value)
                .ok_or("Unknown: the waiting review's point reward is not a point")?;
            mass += point.probability;
            reward += point.probability * score;
            seconds += point.probability * point.elapsed_seconds;
            if reward_bounds.is_some() {
                match self.wait_row_score_enclosure(
                    row,
                    lots,
                    capital_money,
                    capital_money_bounds,
                    constraints,
                    work,
                ) {
                    Ok(Some(score_bounds)) => {
                        let probability = point.probability_bounds
                            .hull(Interval::point(point.probability))
                            .probability()?;
                        reward_bounds = Some(reward_bounds.expect("strict Wait reward bounds remain present")
                            .add(probability.mul(score_bounds)?)?);
                        let time_moment = point.time_moment_bounds
                            .hull(Interval::point(point.probability * point.elapsed_seconds));
                        seconds_bounds = Some(seconds_bounds.expect("strict Wait time bounds remain present")
                            .add(time_moment)?);
                    }
                    Ok(None) => {
                        reward_bounds = None;
                        seconds_bounds = None;
                    }
                    Err(_) => {
                        reward_bounds = None;
                        seconds_bounds = None;
                    }
                }
            }
        }
        if !(mass > 0.0 && seconds > 0.0 && reward.is_finite()) {
            return Err("Unknown: the waiting review has no point mass or duration".into());
        }
        let point = (reward / mass, seconds / mass);
        let point_rate = point.0 / point.1;
        let rate_bounds = reward_bounds.zip(seconds_bounds).and_then(|(reward, seconds)| {
            reward.div_positive(seconds).ok()
                .map(|bounds| bounds.hull(Interval::point(point_rate)))
        });
        Ok(WaitLaw { point, rate_bounds })
    }

    fn wait_row_score_enclosure(
        &self,
        row: &StepRow,
        lots: i64,
        capital_money: f64,
        capital_money_bounds: Interval,
        constraints: &super::reward::OperatingConstraints,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Interval>> {
        let Some(point_reward) = PointRowReward::of_review(self, row, lots, capital_money) else {
            return Ok(None);
        };
        let Some(point_score) = super::inventory::point_score(constraints, &point_reward.reward()) else {
            return Ok(None);
        };
        let point = row.point;
        let Some(price) = point.price else { return Ok(None) };
        let Some(prices) = self.kernel.point_prices.as_ref() else { return Ok(None) };
        let variance_rate = match self.mark_variation.clock {
            super::mark_risk::MarkClock::LocalRenewalEstimate {
                ticks_squared_per_second,
            } => ticks_squared_per_second,
            _ => return Ok(None),
        };
        let impact = match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => {
                let law = match row.measure {
                    Some(measure) => prices.branch_impact.get(measure),
                    None => prices.impact.get(channel),
                };
                let Some(law) = law else { return Ok(None) };
                law.tail_enclosure(0, work)?
            }
            (EventTag::AggregateTrade { .. }, None) => return Ok(None),
            _ => Interval::point(0.0),
        };
        let carried = point.carried_ticks_bounds.hull(Interval::point(price.carried_ticks));
        let change = match row.event {
            EventTag::AggregateTrade { .. } => impact.add(carried)?,
            EventTag::TouchShift { .. } => {
                let shift = i128::from(row.bid_after_ticks)
                    + i128::from(row.ask_after_ticks)
                    - i128::from(self.touch.bid_ticks)
                    - i128::from(self.touch.ask_ticks);
                Interval::from_integer(shift).scale(0.5)?.add(carried)?
            }
            EventTag::Horizon => carried,
        }
        .hull(Interval::point(price.change_ticks));
        let elapsed = point.elapsed_seconds_bounds
            .hull(Interval::point(point.elapsed_seconds));
        if elapsed.lower < 0.0 {
            return Ok(None);
        }
        let variance_rate = variance_rate.hull(Interval::point(variance_rate.midpoint()));
        let variance = variance_rate.mul(elapsed)?.max(Interval::point(0.0));
        let exposure = Interval::from_integer(i128::from(lots))
            .scale(self.money_per_lot_tick)?;
        let value = super::reward::ValueVector {
            maker_notional: Interval::point(0.0),
            profit: exposure.mul(change)?,
            running_risk: exposure.square()?.mul(variance)?,
            resources: [
                Interval::point(0.0),
                capital_money_bounds.hull(Interval::point(capital_money)).mul(elapsed)?,
            ],
        };
        Ok(Some(constraints.score(&value)?.hull(Interval::point(point_score))))
    }

    /// The positive-mass public rows of this review under the point
    /// conditional law (#407 K1/K3/K4), normalized, as the live price ×
    /// quantity scan reads them (#407 K7). Unknown when a row lacks its point
    /// law or point Mark law: never a midpoint.
    pub(super) fn live_point_rows(&self, work: &mut dyn SolverWork) -> Result<Vec<LivePointRow>> {
        work.charge(self.rows.len())?;
        reserve_solver_items::<LivePointRow>(work, self.rows.len())?;
        let mut rows = Vec::with_capacity(self.rows.len());
        for row in self.rows.iter() {
            rows.push(self.live_row(row, row.time_support_seconds, row.point)?);
        }
        let horizon = self.rows.last()
            .filter(|row| row.event == EventTag::Horizon)
            .ok_or("Unknown: live review has no horizon row")?
            .point.elapsed_seconds;
        self.normalize_live_arrivals(rows, horizon)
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
    /// integrated again on its part before v. The same integration splits
    /// continuous rows at inventory value knots so a stopped successor
    /// can use an affine time moment within each piece.
    /// The price response keeps the review's own endpoint H (a row's change
    /// is to H), so truncated rows and whole rows share one coordinate.
    pub(super) fn live_point_rows_until(
        &mut self,
        seconds: f64,
        remaining: f64,
        value_knots: &[f64],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<LivePointRow>> {
        let horizon = self
            .rows
            .iter()
            .map(|row| row.time_support_seconds.upper)
            .fold(0.0, f64::max);
        if !(seconds > 0.0 && seconds <= horizon) {
            return Err("review truncation lies outside the review".into());
        }
        let first = value_knots.partition_point(|&node| node <= remaining - seconds);
        let last = value_knots.partition_point(|&node| node < remaining);
        let knots = value_knots
            .get(first..last)
            .ok_or("invalid live value time window")?;
        if seconds == horizon && knots.is_empty() {
            return self.live_point_rows(work);
        }
        work.charge(self.rows.len().saturating_mul(2))?;
        // Only the rows on the intersected parent bucket split at each knot.
        // Count every possible piece before admitting the output allocation.
        let mut capacity = 1usize;
        let elapsed = |node: f64| remaining - node;
        for row in self
            .rows
            .iter()
            .filter(|row| row.event != EventTag::Horizon)
        {
            let support = row.time_support_seconds;
            let end = support.upper.min(seconds);
            if support.lower < end {
                let first = knots.partition_point(|&node| elapsed(node) >= end);
                let last = knots.partition_point(|&node| elapsed(node) > support.lower);
                capacity = capacity.saturating_add(last - first + 1);
            }
        }
        reserve_solver_items::<LivePointRow>(work, capacity)?;
        work.charge(capacity)?;
        let hazards = self.kernel.point.as_ref()
            .ok_or("Unknown: live review has no point hazards")?;
        let survival = hazards.survival(seconds);
        let survival_bounds = hazards.survival_enclosure(seconds, work)?
            .hull(Interval::point(survival)).probability()?;
        let mut rows = Vec::with_capacity(capacity);
        for index in 0..self.rows.len() {
            let row = &self.rows[index];
            let support = row.time_support_seconds;
            if row.event == EventTag::Horizon {
                if survival > 0.0 || survival_bounds.upper > 0.0 {
                    let price = self.row_price(index, seconds, work)?;
                    let row = &self.rows[index];
                    let carried_ticks_bounds = self.kernel.point_prices.as_ref()
                        .ok_or("Unknown: live review row lacks its conditional price response")?
                        .carried_interval(Interval::point(seconds))?
                        .hull(Interval::point(price.carried_ticks));
                    let live = self.live_row(
                        row,
                        Interval::point(seconds),
                        PointRow {
                            probability: survival,
                            probability_bounds: survival_bounds,
                            elapsed_seconds: seconds,
                            elapsed_seconds_bounds: Interval::point(seconds),
                            time_moment_bounds: survival_bounds.scale(seconds)?
                                .hull(Interval::point(survival * seconds)),
                            carried_ticks_bounds,
                            price: Some(price),
                        },
                    )?;
                    rows.push(live);
                }
                continue;
            }
            let end = support.upper.min(seconds);
            if support.lower >= end {
                continue;
            }
            let first = knots.partition_point(|&node| elapsed(node) >= end);
            let last = knots.partition_point(|&node| elapsed(node) > support.lower);
            if first == last && end == support.upper {
                rows.push(self.live_row(row, support, row.point)?);
                continue;
            }
            let mut start = support.lower;
            for stop in knots[first..last]
                .iter()
                .rev()
                .copied()
                .map(elapsed)
                .chain(std::iter::once(end))
            {
                if stop <= start {
                    continue;
                }
                let point = self.row_piece(index, start, stop, work)?;
                if point.probability > 0.0 || point.probability_bounds.upper > 0.0 {
                    let piece_support = Interval::new(start, stop)?;
                    rows.push(self.live_row(&self.rows[index], piece_support, point)?);
                }
                start = stop;
            }
        }
        self.normalize_live_arrivals(rows, seconds)
    }

    /// Public first arrivals on a partition ending at the next actual
    /// boundary, including its survival atom. The intensity coefficients
    /// are shared across panels and depend only on the public input support.
    /// Private clocks and public marks are outside this measure.
    pub(super) fn conditional_public_panels(
        &self,
        hawkes: &PublicHawkesState<'_>,
        features: &[Interval],
        incoming_ns: [u64; 2],
        boundaries_ns: &[u64],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<PublicArrivalCell>> {
        let [first, last] = incoming_ns;
        if hawkes.law.parameters_sha256 != self.market_parameters_sha256
            || first > last
            || boundaries_ns.len() < 2
            || boundaries_ns[0] != first
            || boundaries_ns[1] < last
            || boundaries_ns.windows(2).any(|ends| ends[0] >= ends[1])
        {
            return Err("invalid public successor partition".into());
        }
        let hazards = self.kernel.point.as_ref()
            .ok_or("Unknown: public successor has no touch-shift law")?;
        let (baseline, coefficients) = hawkes.rates(features, work)?;
        let rates = (&baseline[..], &coefficients[..]);
        let panels = boundaries_ns.len() - 1;
        let sources = baseline.len().saturating_add(hazards.shift.len());
        let capacity = panels.saturating_mul(sources).saturating_add(1);
        reserve_solver_items::<PublicArrivalCell>(work, capacity)?;
        work.charge(capacity)?;
        let mut cells = Vec::with_capacity(capacity);
        for (index, ends) in boundaries_ns.windows(2).enumerate() {
            let [from_ns, to_ns] = [ends[0], ends[1]];
            let from = public_elapsed_ns(incoming_ns, [from_ns; 2])?;
            let to = public_elapsed_ns(incoming_ns, [to_ns; 2])?;
            // Both endpoints depend on the same incoming time. Keep the
            // exact width when the whole panel follows the incoming cell.
            let span = public_elapsed_ns(
                [from_ns, from_ns.max(last)],
                [to_ns; 2],
            )?;
            let panel = hazards.arrival_panel(from, to, span, Some(rates), None, work)?;
            for (source, (mass, first_moment, _)) in panel.sources.into_iter().enumerate() {
                if mass.upper == 0.0 {
                    continue;
                }
                let source = if source < baseline.len() {
                    RowSource::Channel(source)
                } else {
                    RowSource::Shift(source - baseline.len())
                };
                cells.push(PublicArrivalCell { source, time_support_ns: [from_ns, to_ns], mass, first_moment });
            }
            if index + 1 == panels && panel.survival_at_end.upper > 0.0 {
                cells.push(PublicArrivalCell {
                    source: RowSource::Deadline,
                    time_support_ns: [to_ns; 2],
                    mass: panel.survival_at_end,
                    first_moment: panel.survival_at_end.mul(to)?.max(Interval::point(0.0)),
                });
            }
        }
        if !Interval::sum(cells.iter().map(|cell| cell.mass))?.contains(1.0) {
            return Err("public first-arrival cells do not enclose unit mass".into());
        }
        Ok(cells)
    }

    /// Materialize the public first-arrival marginal. A retained print
    /// bounds possible ordinary service, but does not identify private FIFO
    /// service when depth and private events can interleave.
    fn economic_public_successors_from(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        state: &joint_fill::State,
        incoming_ns: [u64; 2],
        end: u64,
        boundary: joint_fill::ReviewBoundary,
        replacement_receipts: [Option<ReplacementReceiptSupport>; 2],
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<joint_fill::ConditionalEvent>> {
        if cut.now_ns != input.now_ns
            || cut.memory_h.as_slice() != input.memory_h
            || cut.features.as_slice() != input.features
            || cut.touch != input.touch
            || cut.touch != self.touch
            || cut.book.invalid.is_some()
            || cut.book.coverage.is_none()
            || cut.book.receive_ns > cut.now_ns
            || cut.official_mark.receive_ns > cut.now_ns
            || cut.official_mark_risk.is_none()
            || end <= cut.now_ns
            || end > cut.operating_end_ns
            || incoming_ns[0] < cut.now_ns
            || incoming_ns[0] > incoming_ns[1]
            || incoming_ns[1] != state.time
            || incoming_ns[0] >= end
            || state.time > end
        {
            return Err("joint public successors require one evidenced Core market cut".into());
        }
        let risk = cut.official_mark_risk.ok_or("joint public successors lack Mark path evidence")?;
        risk.validate(&input.law.parameters_sha256, cut.now_ns, cut.operating_end_ns)?;
        let depth_history_matches_cut = risk.depth_transitions.last()
            .is_some_and(|transition| transition.ends_at_book(cut.book));
        let opening_mark_exact = cut.official_mark.exact_atoms()?;
        let mark_history_matches_cut = risk.receipt_pairs.last().is_some_and(|pair| {
            pair.receive_ns[1] == cut.official_mark.receive_ns
                && pair.exact_atoms[1] == opening_mark_exact
        });
        let unchanged_mark =
            risk.variation == super::mark_risk::MarkVariation::ZERO
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper;
        let project_public = state.settled() && unchanged_mark
            && matches!(&cut.unallocated, Ok([0, 0])) && cut.own_price_bounds.is_empty();
        if state.market != 0 && !project_public {
            return Err("joint market continuation lost its fixed private state or Official Mark".into());
        }
        let mut outstanding_funding = cut.funding_horizon.into_iter()
            .flat_map(|horizon| horizon.settlements.iter().rev())
            .filter(|payment| state.last_funding_ns.is_none_or(|booked| booked < payment.latest_ns));
        let next_funding = outstanding_funding.next();
        let following_funding = outstanding_funding.next();
        // A public survival branch with neither working nor in-flight
        // orders fixes inventory. If Official Mark is fixed as well, the
        // settlement cash is independent of where in its clock support the
        // payment lands. Publish it at the end of that support so earlier
        // branches still carry the unbooked settlement.
        let funding_window = next_funding.filter(|payment| {
            state.settled() && unchanged_mark
                && state.time < payment.earliest_ns && payment.latest_ns <= end
                && following_funding.is_none_or(|following| payment.latest_ns < following.earliest_ns)
        });
        let stop = funding_window.map_or(end, |payment| payment.latest_ns);
        let identified_deadline = state.settled() && unchanged_mark
            && (funding_window.is_some() || next_funding.is_none_or(|payment| payment.earliest_ns > end));
        let materialized = (|| -> Result<Vec<joint_fill::ConditionalEvent>> {
            let mut events = Vec::new();
            let mut emit = |
                cell: PublicArrivalCell,
                trade: Option<PublicTradeSupport>,
                successor_market: Option<usize>,
                replacement_receipt_by_ns: [Option<u64>; 2],
                probability: Interval,
                split: bool,
                work: &mut dyn SolverWork,
            | -> Result<()> {
                if probability.upper == 0.0 {
                    return Ok(());
                }
                if events.len() == events.capacity() {
                    let additional = events.capacity().max(1);
                    reserve_solver_items::<joint_fill::ConditionalEvent>(work, additional)?;
                    events.try_reserve_exact(additional)
                        .map_err(|_| "joint public successor allocation failed")?;
                }
                let public_survival = cell.source == RowSource::Deadline;
                let rejected_post = if public_survival && unchanged_mark
                    && matches!(boundary, joint_fill::ReviewBoundary::WorkSettlement { .. })
                    && state.orders == [None; 2] && state.deferred == [None; 2]
                    && state.awaiting_receipt == [None; 2]
                    && state.pending.iter().flatten().count() == 1
                {
                    (0..2).find_map(|side| {
                        let command = state.pending[side]?;
                        let by = replacement_receipt_by_ns[side]?;
                        (command.kind == joint_fill::CommandKind::Post
                            && state.time < by && by <= cell.time_support_ns[1]
                            && next_funding.is_none_or(|payment| by < payment.earliest_ns))
                            .then_some((side, command.id, by))
                    })
                } else {
                    None
                };
                let identified = identified_deadline && public_survival;
                let mut changes = Vec::new();
                let mut time_support = cell.time_support_ns;
                if let Some((side, command, by)) = rejected_post {
                    // This Post never had a venue order. The observed refusal
                    // releases the local reservation when the receipt arrives.
                    // Survival to the public boundary covers this entire
                    // receipt cell, including the uncertain receipt time.
                    reserve_solver_items::<joint_fill::Change>(work, 1)?;
                    changes.push(joint_fill::Change::Resolve {
                        side, command, effect: joint_fill::Effect::Reject,
                    });
                    time_support = [state.time, by];
                } else if identified && let Some(payment) = funding_window {
                    reserve_solver_items::<joint_fill::Change>(work, 1)?;
                    changes.push(joint_fill::Change::FundingRateSupport {
                        window_ns: [payment.earliest_ns, payment.latest_ns],
                        rate: payment.rate,
                        cash: Interval::point(payment.cash.at(state.inventory)),
                    });
                }
                let knowledge = if identified || rejected_post.is_some() || successor_market.is_some() {
                    joint_fill::SuccessorKnowledge::Bounded
                } else {
                    joint_fill::SuccessorKnowledge::Unidentified(PublicSuccessorSupport {
                        source: cell.source,
                        trade,
                        depth_history_matches_cut,
                        mark_history_matches_cut,
                        replacement_receipt_by_ns,
                        rejected_predecessors: std::array::from_fn(|side| {
                            replacement_receipt_by_ns[side]
                                .and(replacement_receipts[side].and_then(|support| support.rejected_predecessor))
                        }),
                        resource_limited: false,
                    })
                };
                events.push(joint_fill::ConditionalEvent {
                    event: joint_fill::Event {
                        mass: 0.0,
                        time: time_support[1],
                        market: successor_market.unwrap_or(state.market),
                        changes,
                    },
                    probability,
                    time_support_ns: time_support,
                    holding_moment: (!split).then_some(cell.first_moment),
                    triggers_review: false,
                    successor_knowledge: knowledge,
                });
                Ok(())
            };
            let key = (state.market, incoming_ns, stop, project_public);
            if !partitions.cells.contains_key(&key) {
                reserve_solver_items::<(EconomicPublicPartitionKey, Vec<EconomicPublicCell>)>(work, 1)?;
                let cells = self.economic_public_partition(cut, input, key, partitions, work)?;
                partitions.cells.insert(key, cells);
            }
            let cells = &partitions.cells[&key];
            let branches = |side: usize| -> Result<_> {
                replacement_receipts[side].map_or(
                    Ok([
                        (None, Interval::point(1.0)),
                        (None, Interval::point(0.0)),
                        (None, Interval::point(0.0)),
                    ]),
                    ReplacementReceiptSupport::branches,
                )
            };
            let bid = branches(0)?;
            let ask = branches(1)?;
            let branch_count = |branches: &[(Option<u64>, Interval); 3]| {
                branches.iter().filter(|(_, mass)| mass.upper > 0.0).count()
            };
            let split = replacement_receipts.iter().any(Option::is_some);
            let one = Interval::point(1.0);
            work.charge(cells.len().saturating_mul(branch_count(&bid).saturating_mul(branch_count(&ask))))?;
            for &EconomicPublicCell { arrival: cell, trade, successor_market } in cells {
                if !split {
                    emit(cell, trade, successor_market, [None; 2], cell.mass, false, work)?;
                    continue;
                }
                // All three marginals refer to the same conditioning node.
                // No public/private or cross-side independence is assumed.
                for (bid_by, bid_mass) in bid.into_iter().filter(|(_, mass)| mass.upper > 0.0) {
                    for (ask_by, ask_mass) in ask.into_iter().filter(|(_, mass)| mass.upper > 0.0) {
                        let lower = cell.mass.add(bid_mass)?.add(ask_mass)?
                            .sub(one)?.sub(one)?.lower.max(0.0);
                        let upper = cell.mass.upper.min(bid_mass.upper).min(ask_mass.upper);
                        emit(cell, trade, successor_market, [bid_by, ask_by], Interval::new(lower, upper)?, true, work)?;
                    }
                }
            }
            Ok(events)
        })();
        match materialized {
            Ok(events) => Ok(events),
            Err(error) if super::inventory::solver_resource_exhausted(&error.to_string()) => {
                Self::economic_unread_successor(state, incoming_ns, end, true, work)
            }
            Err(error) => Err(error),
        }
    }

    fn economic_unread_successor(
        state: &joint_fill::State,
        incoming_ns: [u64; 2],
        end: u64,
        resource_limited: bool,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<joint_fill::ConditionalEvent>> {
        work.reserve_memory(std::mem::size_of::<joint_fill::ConditionalEvent>())?;
        Ok(vec![joint_fill::ConditionalEvent {
            event: joint_fill::Event {
                mass: 0.0,
                time: end,
                market: state.market,
                changes: Vec::new(),
            },
            probability: Interval::point(1.0),
            time_support_ns: [incoming_ns[0], end],
            holding_moment: None,
            triggers_review: false,
            successor_knowledge: joint_fill::SuccessorKnowledge::Unidentified(
                PublicSuccessorSupport {
                    source: RowSource::Unresolved,
                    trade: None,
                    depth_history_matches_cut: false,
                    mark_history_matches_cut: false,
                    replacement_receipt_by_ns: [None; 2],
                    rejected_predecessors: [None; 2],
                    resource_limited,
                },
            ),
        }])
    }

    fn economic_public_partition(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        (market, incoming_ns, stop, project_public): EconomicPublicPartitionKey,
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<EconomicPublicCell>> {
        let (hawkes, features, bbo, touch_atoms) = if market == 0 {
            let opening = PublicHawkesState::at_cut(input, work)?;
            let hawkes = if incoming_ns[0] == input.now_ns {
                opening
            } else {
                opening.after_event(public_elapsed_ns([input.now_ns; 2], incoming_ns)?, None, work)?
            };
            reserve_solver_items::<Interval>(work, input.features.len())?;
            let features = input.features.iter().copied().map(Interval::point).collect::<Vec<_>>();
            let touch_atoms = cut.book.bids.last_key_value().zip(cut.book.asks.first_key_value())
                .map(|((_, &bid), (_, &ask))| [bid, ask]);
            (hawkes, features, Some([input.touch.bid_ticks, input.touch.ask_ticks]), touch_atoms)
        } else {
            let node = partitions.markets.get(market - 1)
                .ok_or("joint public partition has no conditioning state")?;
            reserve_solver_items::<Interval>(work, node.memory.len().saturating_add(node.features.len()))?;
            let hawkes = PublicHawkesState { law: input.law, memory: node.memory.clone() };
            // A funding or calendar survival atom may have advanced the
            // clock without changing this market coordinate.
            let hawkes = if node.time_support_ns == incoming_ns {
                hawkes
            } else {
                hawkes.after_event(public_elapsed_ns(node.time_support_ns, incoming_ns)?, None, work)?
            };
            (hawkes, node.features.clone(), node.bbo, node.touch_atoms)
        };
        let mut stops = [stop; ARRIVAL_BOUNDARIES_NS.len() + 2];
        stops[0] = incoming_ns[0];
        let mut last = 1;
        for offset in ARRIVAL_BOUNDARIES_NS {
            let Some(at) = incoming_ns[0].checked_add(offset).filter(|&at| at < stop) else {
                break;
            };
            if at >= incoming_ns[1] {
                stops[last] = at;
                last += 1;
            }
        }
        let mut cells = Vec::new();
        let mut retain = |
            cell: PublicArrivalCell,
            trade: Option<PublicTradeSupport>,
            next: Option<&PublicHawkesState<'_>>,
            work: &mut dyn SolverWork,
        | -> Result<()> {
            if cells.len() == cells.capacity() {
                let additional = cells.capacity().max(1);
                reserve_solver_items::<EconomicPublicCell>(work, additional)?;
                cells.try_reserve_exact(additional)
                    .map_err(|_| "joint public partition allocation failed")?;
            }
            let successor_market = if project_public
                && incoming_ns[1] < cell.time_support_ns[1] && cell.time_support_ns[1] < stop
                && let Some(next) = next
            {
                let mark = trade.and_then(|trade| trade.aligned);
                Some(partitions.push_market_node(input, next, cell.time_support_ns, mark, work)?)
            } else {
                None
            };
            cells.push(EconomicPublicCell { arrival: cell, trade, successor_market });
            Ok(())
        };
        for cell in self.conditional_public_panels(
            &hawkes,
            &features,
            incoming_ns,
            &stops[..=last],
            work,
        )? {
            let is_aggregate_trade = match cell.source {
                RowSource::Channel(channel) => matches!(
                    input.law.parameters.channels
                        .get(channel)
                        .ok_or("public successor names an unknown market channel")?
                        .kind,
                    crate::joint::hawkes::EventKind::ConsumeBid
                        | crate::joint::hawkes::EventKind::ConsumeAsk,
                ),
                RowSource::Shift(_) | RowSource::Deadline | RowSource::Unresolved => false,
            };
            if is_aggregate_trade {
                cell.trade_successors(
                    &hawkes,
                    incoming_ns,
                    bbo,
                    project_public.then_some(touch_atoms).flatten(),
                    input.price_response,
                    work,
                    |next, piece, trade, work| retain(piece, Some(trade), Some(next), work),
                )?;
            } else if project_public && matches!(cell.source, RowSource::Shift(_))
                && incoming_ns[1] < cell.time_support_ns[1] && cell.time_support_ns[1] < stop
            {
                let elapsed = public_elapsed_ns(incoming_ns, cell.time_support_ns)?;
                let next = hawkes.after_event(elapsed, None, work)?;
                retain(cell, None, Some(&next), work)?;
            } else {
                retain(cell, None, None, work)?;
            }
        }
        Ok(cells)
    }

    /// Open an economic review from the committed Core market cut using
    /// the public first-arrival marginal. The tail reader must retain every
    /// joint ordering compatible with each public cell, including reviews
    /// before that cell. The opening private-state law is supplied by the
    /// Core action builder. Unidentified-path economics are bounded from this
    /// cut's actual Mark, Funding, order and capital supports.
    fn economic_public_review_from(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        initial: Vec<(joint_fill::State, joint_fill::ConditionalMass)>,
        opening_coverage: OpeningQueueCoverage,
        plan: Option<&crate::joint::control::Plan>,
        boundary: joint_fill::ReviewBoundary,
        requests_at_cut: u32,
        price_running_risk: bool,
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<joint_fill::TerminalLaw> {
        if cut.now_ns != input.now_ns
            || cut.memory_h.as_slice() != input.memory_h
            || cut.features.as_slice() != input.features
            || cut.touch != input.touch
            || cut.touch != self.touch
            || cut.book.invalid.is_some()
            || cut.book.coverage.is_none()
            || cut.book.receive_ns > cut.now_ns
            || cut.official_mark.receive_ns > cut.now_ns
            || cut.official_mark_risk.is_none()
            || cut.funding_horizon.is_none()
            || cut.funding_time_support_ns[0] > cut.funding_time_support_ns[1]
        {
            return Err("joint public review requires one evidenced Core economic cut".into());
        }
        let risk = cut.official_mark_risk.ok_or("joint public review lacks Mark path evidence")?;
        risk.validate(&input.law.parameters_sha256, cut.now_ns, cut.operating_end_ns)?;
        input.execution.fill_price_residual.validate()?;
        let mark_scale = i128::from(cut.tick_atoms)
            .checked_mul(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)))
            .filter(|scale| *scale > 0)
            .ok_or("joint Official Mark tick scale overflow")?;
        let current_mark_ticks = Interval::from_integer(cut.official_mark.exact_atoms()?)
            .div_positive(Interval::from_integer(mark_scale))?;
        if current_mark_ticks.lower < cut.mark_domain_ticks.lower
            || current_mark_ticks.upper > cut.mark_domain_ticks.upper
        {
            return Err("joint Official Mark lies outside the evidenced valuation domain".into());
        }
        let funding = cut.funding_horizon.ok_or("joint public review lacks Funding horizon evidence")?;
        let next_funding_matches_cut = funding.settlements.last().is_some_and(|settlement| {
            settlement.earliest_ns <= cut.funding_time_support_ns[0]
                && cut.funding_time_support_ns[1] <= settlement.latest_ns
        }) || (funding.settlements.is_empty()
            && cut.funding_time_support_ns[0] > cut.operating_end_ns);
        if funding.operating_end_ns != cut.operating_end_ns
            || funding.valid_until_ns < cut.operating_end_ns
            || funding.first_excluded_earliest_ns <= cut.operating_end_ns
            || !next_funding_matches_cut
            || !super::model::is_sha256(&funding.model_sha256)
            || !super::model::is_sha256(&funding.authorization_sha256)
            || !super::model::is_sha256(&funding.schedule_sha256)
            || !super::model::is_sha256(&funding.valuation_cut_sha256)
            || funding.settlements.windows(2).any(|pair|
                pair[0].earliest_ns <= pair[1].earliest_ns
                    || pair[0].latest_ns <= pair[1].latest_ns)
            || funding.settlements.iter().any(|settlement|
                settlement.earliest_ns <= cut.now_ns
                    || settlement.latest_ns < settlement.earliest_ns
                    || settlement.latest_ns > cut.operating_end_ns
                    || settlement.rate.validate().is_err()
                    || !settlement.point_rate.is_finite()
                    || !settlement.rate.contains(settlement.point_rate)
                    || !settlement.point_data_weight.is_finite()
                    || settlement.point_data_weight < 0.0
                    || !super::model::is_sha256(&settlement.rate_evidence_sha256)
                    || settlement.cash.validate().is_err())
        {
            return Err("joint public review Funding evidence does not cover this cut".into());
        }
        funding.through.validate()?;
        let fixed_mark = risk.variation == super::mark_risk::MarkVariation::ZERO
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper;
        let mark_at = |market| {
            if market == 0 || fixed_mark {
                Ok(cut.official_mark.clone())
            } else {
                Err("joint public review market is outside its Core cut".into())
            }
        };
        let maker_fee = super::reward::MakerFee::new(cut.contract, cut.now_ns)?
            .with_fee_residual_law(&input.execution.fee_residual)?;
        let unresolved_tail = |state: &joint_fill::State, path: joint_fill::UnresolvedPath| {
            Self::core_joint_tail_economics(
                cut,
                state,
                path,
                &maker_fee,
                &input.execution.fill_price_residual,
                price_running_risk,
            )
        };
        let economics = joint_fill::PathEconomics {
            contract: cut.contract,
            maker_fee: &maker_fee,
            fill_price_residual: &input.execution.fill_price_residual,
            requests_at_cut,
            official_mark: &mark_at,
            unresolved_tail: &unresolved_tail,
        };
        let end = cut.operating_end_ns.min(match boundary {
            joint_fill::ReviewBoundary::Review { scheduled_ns } => scheduled_ns,
            joint_fill::ReviewBoundary::WorkSettlement { cutoff_ns } => cutoff_ns,
        });
        let mut replacement_receipts = [None; 2];
        if let (OpeningQueueCoverage::Expanded, Some((state, _)), Some(latency)) = (
            opening_coverage, initial.first(), input.execution.confirmation_latency.as_ref(),
        ) {
            let checkpoint = funding.settlements.iter().rev()
                .map(|payment| payment.earliest_ns)
                .find(|&at| cut.now_ns < at && at < end)
                .unwrap_or_else(|| cut.now_ns + end.saturating_sub(cut.now_ns) / 2);
            for (side, support) in replacement_receipts.iter_mut().enumerate() {
                let Some(command) = state.pending[side].filter(|_| state.awaiting_receipt[side].is_none()) else {
                    continue;
                };
                let existing = cut.pending.iter().find(|existing| existing.command_id == command.id);
                let decision_ns = if let Some(existing) = existing {
                    if existing.sent_ns.is_none() {
                        continue;
                    }
                    existing.decision_ns
                } else {
                    let is_immediate = plan.is_some_and(|plan| plan.commands.iter()
                        .any(|candidate| candidate.id == command.id && candidate.after_ack.is_empty()));
                    if !is_immediate {
                        continue;
                    }
                    cut.now_ns
                };
                *support = ReplacementReceiptSupport::from_clock(
                    state, command, existing.is_some(), latency, decision_ns, checkpoint, end,
                )?;
            }
        }
        joint_fill::economic_review_from(
            initial.iter().copied(),
            cut.operating_end_ns,
            boundary,
            |state, incoming, limit, work| {
                if limit != end {
                    return Err("joint economic successor horizon differs from its Core cut".into());
                }
                match opening_coverage {
                    OpeningQueueCoverage::Expanded => {}
                    OpeningQueueCoverage::Unobserved => {
                        return Self::economic_unread_successor(state, incoming, end, false, work);
                    }
                    OpeningQueueCoverage::Budget => {
                        return Self::economic_unread_successor(state, incoming, end, true, work);
                    }
                }
                let mut receipts = [None; 2];
                if state.time == cut.now_ns && replacement_receipts.iter().any(Option::is_some) {
                    let index = initial.binary_search_by_key(state, |(opening, _)| *opening)
                        .map_err(|_| "receipt support lost its opening FIFO atom")?;
                    let opening_mass = initial[index].1.enclosure.lower;
                    for (conditioned, marginal) in receipts.iter_mut().zip(replacement_receipts) {
                        if let Some(marginal) = marginal {
                            *conditioned = marginal.on_opening_atom(opening_mass)?;
                        }
                    }
                }
                self.economic_public_successors_from(
                    cut, input, state, incoming, end, boundary, receipts, partitions, work,
                )
            },
            &economics,
            work,
        )?.with_fill_price_residual(&input.execution.fill_price_residual)
    }

    /// Build the opening joint state directly from the Core cut. The queue
    /// beliefs on the two sides are kept as a support coupling. A missing
    /// belief uses every position within its Core depth bound. A single
    /// unread tail retains the exposure when depth is unobserved or the
    /// work budget prevents expansion.
    fn core_initial_joint_states(
        cut: &super::select::ControlInputs<'_>,
        plan: Option<&crate::joint::control::Plan>,
        work: &mut dyn SolverWork,
    ) -> Result<(Vec<(joint_fill::State, joint_fill::ConditionalMass)>, OpeningQueueCoverage)> {
        fn queue_atoms(
            order: &super::execution::OrderBelief,
            fallback_upper: Option<i64>,
            work: &mut dyn SolverWork,
        ) -> Result<Vec<(u64, Interval)>> {
            if let Some(belief) = &order.queue_ahead {
                work.charge(belief.atoms().len())?;
                reserve_solver_items::<(u64, Interval)>(work, belief.atoms().len())?;
                return belief.atoms().iter().map(|&(lots, mass)| {
                    let ahead = u64::try_from(lots).map_err(|_| "negative Core FIFO belief")?;
                    Ok((ahead, Interval::point(mass).probability()?))
                }).collect();
            }
            let upper = match (fallback_upper, order.same_level_ahead_lots) {
                (Some(current), Some(tracked)) => Some(current.min(tracked)),
                (current, tracked) => current.or(tracked),
            }.ok_or("Unknown: working order has no FIFO support or covered depth bound")?;
            let upper = u64::try_from(upper).map_err(|_| "negative Core FIFO limit")?;
            let count = usize::try_from(upper.checked_add(1).ok_or("FIFO support size overflow")?)
                .map_err(|_| "FIFO support size overflow")?;
            work.charge(count)?;
            reserve_solver_items::<(u64, Interval)>(work, count)?;
            let mass = if upper == 0 { Interval::point(1.0) } else { Interval::new(0.0, 1.0)? };
            Ok((0..=upper).map(|ahead| (ahead, mass)).collect())
        }

        let mut orders = [None; 2];
        let mut queue_orders = [None; 2];
        for order in cut.orders.iter().filter(|order| order.remaining_lots > 0) {
            if order.reduce_only {
                return Err("joint economic kernel requires protective-order successor evidence".into());
            }
            let pending_post = cut.pending.iter().any(|command| {
                command.order_id == order.order_id
                    && command.operation == super::model::CommandOperation::Post
            });
            if pending_post && !order.resting {
                continue;
            }
            if !matches!(order.side, -1 | 1) {
                return Err("joint Core cut has an order on an invalid side".into());
            }
            let side = usize::from(order.side < 0);
            if orders[side].is_some() {
                return Err("joint Core cut has more than one working order on a side".into());
            }
            let generation = order.generation;
            let ahead = order
                .queue_ahead
                .as_ref()
                .and_then(|belief| belief.deepest().try_into().ok())
                .or_else(|| order.same_level_ahead_lots.and_then(|lots| lots.max(0).try_into().ok()))
                .unwrap_or(0);
            orders[side] = Some(joint_fill::Order {
                generation,
                price_ticks: order.price_ticks,
                ahead,
                remaining: order.remaining_lots as u64,
            });
            let price_atoms = order.price_ticks.checked_mul(cut.tick_atoms)
                .ok_or("joint working order price exceeds native precision")?;
            let fallback = super::execution::covered_depth_lots(
                cut.book, order.side, price_atoms, cut.lot_atoms,
            );
            queue_orders[side] = Some((order, fallback));
        }

        let mut pending = [None; 2];
        let mut awaiting_receipt = [None; 2];
        let mut deferred = [None; 2];
        for command in &cut.pending {
            if !matches!(command.side, -1 | 1) {
                return Err("joint Core command has an invalid physical side".into());
            }
            let side = usize::from(command.side < 0);
            if command.waiting_after_ack.is_none() && pending[side].is_some() {
                return Err("joint Core cut has more than one command on a side".into());
            }
            if command.command_id == 0 {
                return Err("joint Core command has no committed identity".into());
            }
            let observed_order = cut.orders.iter()
                .find(|order| order.order_id == command.order_id)
                .filter(|order| order.resting && order.remaining_lots > 0);
            let (generation, kind, replacement, observed_outcome) = match command.operation {
                super::model::CommandOperation::Post => {
                    if let Some(order) = observed_order {
                        if order.generation != command.order_generation {
                            return Err("joint observed Post generation differs from its Core command".into());
                        }
                        let sent_ns = command.sent_ns
                            .ok_or("joint observed Post has no durable send time")?;
                        if sent_ns > cut.now_ns {
                            return Err("joint observed Post send follows the Core cut".into());
                        }
                        (
                            order.generation,
                            joint_fill::CommandKind::Post,
                            Some(joint_fill::RequestedOrder {
                                price_ticks: order.price_ticks,
                                lots: u64::try_from(order.remaining_lots)
                                    .map_err(|_| "joint observed Post remainder is negative")?,
                            }),
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                        )
                    } else if command.fully_filled_generation == Some(command.order_generation) {
                        let (_, price, _) = command.post.ok_or("joint filled Post lost its order intent")?;
                        let sent_ns = command.sent_ns.or(command.attempted_ns)
                            .ok_or("joint filled Post has no durable attempt")?;
                        (
                            command.order_generation,
                            joint_fill::CommandKind::Post,
                            Some(joint_fill::RequestedOrder { price_ticks: price, lots: 0 }),
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                        )
                    } else {
                        let (_, price, lots) = command.post.ok_or("joint Post lost its order intent")?;
                        (
                            command.order_generation,
                            joint_fill::CommandKind::Post,
                            Some(joint_fill::RequestedOrder {
                                price_ticks: price,
                                lots: u64::try_from(lots)
                                    .map_err(|_| "joint Post quantity is negative")?,
                            }),
                            None,
                        )
                    }
                }
                super::model::CommandOperation::Cancel => (
                    command.order_generation,
                    joint_fill::CommandKind::Cancel,
                    None,
                    None,
                ),
                super::model::CommandOperation::Amend => {
                    let new_generation = command.new_generation
                        .ok_or("joint Amend lost its requested generation")?;
                    let (price, total) = command.amend.ok_or("joint Amend lost its order intent")?;
                    if let Some(order) = observed_order.filter(|order| order.generation == new_generation) {
                        let sent_ns = command.sent_ns
                            .ok_or("joint observed Amend has no durable send time")?;
                        if sent_ns > cut.now_ns {
                            return Err("joint observed Amend send follows the Core cut".into());
                        }
                        (
                            new_generation,
                            joint_fill::CommandKind::Amend {
                                previous_generation: command.order_generation,
                            },
                            Some(joint_fill::RequestedOrder {
                                price_ticks: order.price_ticks,
                                lots: u64::try_from(order.remaining_lots)
                                    .map_err(|_| "joint observed Amend remainder is negative")?,
                            }),
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns])),
                        )
                    } else {
                        let lots = total.saturating_sub(command.booked_filled_lots).max(0);
                        let observed = if command.fully_filled_generation == Some(new_generation) {
                            let sent_ns = command.sent_ns.or(command.attempted_ns)
                                .ok_or("joint filled Amend has no durable attempt")?;
                            Some((joint_fill::CommandOutcome::Installed, [sent_ns, cut.now_ns]))
                        } else {
                            None
                        };
                        (
                            new_generation,
                            joint_fill::CommandKind::Amend {
                                previous_generation: command.order_generation,
                            },
                            Some(joint_fill::RequestedOrder {
                                price_ticks: price,
                                lots: u64::try_from(lots)
                                    .map_err(|_| "joint Amend remainder is negative")?,
                            }),
                            observed,
                        )
                    }
                }
            };
            let intent = joint_fill::PendingCommand {
                id: command.command_id,
                kind,
                generation,
                replacement,
            };
            if let Some(after_ack) = command.waiting_after_ack {
                if observed_outcome.is_some() || deferred[side].is_some()
                    || command.attempted_ns.is_some() || command.sent_ns.is_some()
                {
                    return Err("joint waiting command contradicts the Core cut".into());
                }
                deferred[side] = Some(joint_fill::DeferredCommand { command: intent, after_ack });
                continue;
            }
            pending[side] = Some(intent);
            if let Some((outcome, outcome_support_ns)) = observed_outcome {
                awaiting_receipt[side] = Some(joint_fill::AwaitingReceipt {
                    outcome,
                    outcome_support_ns,
                });
            }
        }

        if let Some(plan) = plan {
            plan.validate()?;
            if plan.commands.is_empty() {
                return Err("joint Core candidate plan is empty".into());
            }
            let side_for_order = |order_id: u64| {
                cut.orders
                    .iter()
                    .find(|order| order.order_id == order_id)
                    .map(|order| usize::from(order.side < 0))
                    .ok_or("joint candidate command names no Core order")
            };
            for command in &plan.commands {
                let (side, pending_command) = match &command.action {
                    crate::joint::control::Action::Post { key, side, price, lots } => (
                        usize::from(*side < 0),
                        joint_fill::PendingCommand {
                            id: command.id,
                            kind: joint_fill::CommandKind::Post,
                            generation: key.generation,
                            replacement: Some(joint_fill::RequestedOrder {
                                price_ticks: *price,
                                lots: *lots as u64,
                            }),
                        },
                    ),
                    crate::joint::control::Action::Cancel { key } => (
                        side_for_order(key.id)?,
                        joint_fill::PendingCommand {
                            id: command.id,
                            kind: joint_fill::CommandKind::Cancel,
                            generation: key.generation,
                            replacement: None,
                        },
                    ),
                    crate::joint::control::Action::Amend {
                        key,
                        new_generation,
                        price,
                        total_lots,
                    } => {
                        let order = cut.orders
                            .iter()
                            .find(|order| order.order_id == key.id)
                            .ok_or("joint candidate amendment names no Core order")?;
                        let side = side_for_order(key.id)?;
                        let remaining = total_lots.saturating_sub(order.filled_lots.max(0));
                        (
                            side,
                            joint_fill::PendingCommand {
                                id: command.id,
                                kind: joint_fill::CommandKind::Amend {
                                    previous_generation: key.generation,
                                },
                                generation: *new_generation,
                                replacement: Some(joint_fill::RequestedOrder {
                                    price_ticks: *price,
                                    lots: u64::try_from(remaining)
                                        .map_err(|_| "joint candidate amendment remainder is negative")?,
                                }),
                            },
                        )
                    }
                    crate::joint::control::Action::Reduce { .. } => {
                        return Err("joint economic kernel does not price protective Reduce commands".into())
                    }
                };
                if command.after_ack.is_empty() {
                    if pending[side].is_some() {
                        return Err("joint candidate commands conflict on a Core order side".into());
                    }
                    pending[side] = Some(pending_command);
                } else {
                    if deferred[side].is_some() || command.after_ack.len() > joint_fill::MAX_COMMAND_DEPENDENCIES {
                        return Err("joint candidate exceeds the waiting command support on its side".into());
                    }
                    let mut after_ack = [0; joint_fill::MAX_COMMAND_DEPENDENCIES];
                    after_ack[..command.after_ack.len()].copy_from_slice(&command.after_ack);
                    after_ack.sort_unstable();
                    deferred[side] = Some(joint_fill::DeferredCommand { command: pending_command, after_ack });
                }
            }
        }

        let initial = joint_fill::State {
            market: 0,
            time: cut.now_ns,
            orders,
            pending,
            deferred,
            awaiting_receipt,
            fills: [0; 2],
            inventory: cut.inventory_lots,
            last_funding_ns: None,
        };
        let unread = |coverage, work: &mut dyn SolverWork| -> Result<_> {
            // These envelopes use the generations and remainders for
            // every possible queue position, including an unseen level.
            work.reserve_memory(std::mem::size_of::<(joint_fill::State, joint_fill::ConditionalMass)>())?;
            let unit = joint_fill::ConditionalMass::from_estimate(1.0, Interval::point(1.0))?;
            Ok((vec![(initial, unit)], coverage))
        };
        if queue_orders.iter().flatten().any(|(order, within_depth)| {
            order.queue_ahead.is_none() && order.same_level_ahead_lots.is_none() && within_depth.is_none()
        }) {
            return unread(OpeningQueueCoverage::Unobserved, work);
        }
        let expand = |work: &mut dyn SolverWork| -> Result<_> {
            let build = |side: usize, work: &mut dyn SolverWork| {
                queue_orders[side].map_or_else(
                    || Ok(Vec::new()),
                    |(order, fallback)| queue_atoms(order, fallback, work),
                )
            };
            let order_atoms = [build(0, work)?, build(1, work)?];
            let empty_queue = [(0, Interval::point(1.0))];
            let [left, right] = order_atoms.each_ref().map(|atoms| {
                if atoms.is_empty() { &empty_queue[..] } else { atoms.as_slice() }
            });
            let capacity = left.len().checked_mul(right.len()).ok_or("joint FIFO support size overflow")?;
            work.charge(capacity)?;
            reserve_solver_items::<(joint_fill::State, joint_fill::ConditionalMass)>(work, capacity)?;
            let mut states = Vec::with_capacity(capacity);
            let one = Interval::point(1.0);
            for &(bid_ahead, bid_bound) in left {
                for &(ask_ahead, ask_bound) in right {
                    let lower = bid_bound.add(ask_bound)?.sub(one)?.lower.max(0.0);
                    let upper = bid_bound.upper.min(ask_bound.upper);
                    if upper == 0.0 {
                        continue;
                    }
                    let enclosure = Interval::new(lower, upper)?;
                    let estimate = if enclosure.lower == enclosure.upper {
                        enclosure.lower
                    } else {
                        0.0
                    };
                    let mut state = initial;
                    if let Some(order) = &mut state.orders[0] {
                        order.ahead = bid_ahead;
                    }
                    if let Some(order) = &mut state.orders[1] {
                        order.ahead = ask_ahead;
                    }
                    states.push((
                        state,
                        joint_fill::ConditionalMass::from_estimate(estimate, enclosure)?,
                    ));
                }
            }
            if states.is_empty() {
                return Err("joint Core cut has no positive opening queue support".into());
            }
            Ok(states)
        };
        match expand(work) {
            Ok(states) => Ok((states, OpeningQueueCoverage::Expanded)),
            Err(error) if super::inventory::solver_resource_exhausted(&error) => {
                unread(OpeningQueueCoverage::Budget, work)
            }
            Err(error) => Err(error),
        }
    }

    /// Convenience producer used by the Core and Live Search. It is the
    /// single entry point that turns a real cut into a joint terminal law.
    pub(super) fn economic_core_review_from(
        &self,
        cut: &super::select::ControlInputs<'_>,
        input: &KernelInput<'_>,
        plan: Option<&crate::joint::control::Plan>,
        boundary: joint_fill::ReviewBoundary,
        requests_at_cut: u32,
        price_running_risk: bool,
        partitions: &mut EconomicPublicPartitions,
        work: &mut dyn SolverWork,
    ) -> Result<joint_fill::TerminalLaw> {
        let requests_at_cut = if let Some(plan) = plan {
            if usize::try_from(requests_at_cut).ok() != Some(plan.commands.len()) {
                return Err("joint candidate request count differs from its plan".into());
            }
            u32::try_from(plan.commands.iter().filter(|command| command.after_ack.is_empty()).count())
                .map_err(|_| "joint opening request count overflow")?
        } else {
            requests_at_cut
        };
        let (initial, opening_coverage) = Self::core_initial_joint_states(cut, plan, work)?;
        self.economic_public_review_from(
            cut,
            input,
            initial,
            opening_coverage,
            plan,
            boundary,
            requests_at_cut,
            price_running_risk,
            partitions,
            work,
        )
    }

    /// Bound every economic contribution on an unresolved path using only
    /// the Core cut's reachable order, Mark, Funding and capital domains.
    /// These bounds deliberately retain unidentified event orderings instead
    /// of assigning them a point mass.
    pub(super) fn core_joint_tail_economics(
        cut: &super::select::ControlInputs<'_>,
        state: &joint_fill::State,
        path: joint_fill::UnresolvedPath,
        maker_fee: &super::reward::MakerFee,
        fill_price_residual: &super::model::FillPriceResidualLaw,
        price_running_risk: bool,
    ) -> Result<joint_fill::TailEconomics> {
        let boundary_ns = match path.boundary {
            joint_fill::ReviewBoundary::Review { scheduled_ns }
            | joint_fill::ReviewBoundary::WorkSettlement { cutoff_ns: scheduled_ns } => {
                scheduled_ns.min(path.operating_end_ns)
            }
        };
        let work_stop = path.certified_work_settlement(state);
        let stop_ns = work_stop.map_or(boundary_ns, |[_, last]| last);
        let start_ns = path.incoming_ns[0].min(stop_ns);
        let duration_ns = stop_ns.saturating_sub(start_ns);
        let seconds = Interval::from_integer(i128::from(duration_ns))
            .div_positive(Interval::point(1_000_000_000.0))?;
        let max_seconds = seconds.upper;

        let deferred = path.retained_deferred(state);
        let order_exposures = [0, 1].map(|side| [
            state.orders[side].map(|order| (order.price_ticks, order.remaining)),
            state.pending[side].filter(|_| state.awaiting_receipt[side].is_none())
                .and_then(|command| command.replacement)
                .filter(|order| order.lots > 0)
                .map(|order| (order.price_ticks, order.lots)),
            deferred[side].and_then(|deferred| deferred.command.replacement)
                .filter(|order| order.lots > 0)
                .map(|order| (order.price_ticks, order.lots)),
        ]);
        let inventory_bounds = [
            i128::from(state.inventory) - i128::from(path.remaining_fill_capacity(state, 1)?),
            i128::from(state.inventory) + i128::from(path.remaining_fill_capacity(state, 0)?),
        ];
        let [lowest_inventory, highest_inventory] = [
            i64::try_from(inventory_bounds[0]).map_err(|_| "joint tail inventory support overflow")?,
            i64::try_from(inventory_bounds[1]).map_err(|_| "joint tail inventory support overflow")?,
        ];
        let inventory_lots = i64::try_from(lowest_inventory.unsigned_abs().max(highest_inventory.unsigned_abs()))
            .map_err(|_| "joint tail inventory support overflow")?;
        let position_atoms = inventory_lots
            .checked_mul(cut.lot_atoms)
            .ok_or("joint tail position atoms overflow")?;
        let exact_scale = i128::from(cut.tick_atoms)
            .checked_mul(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)))
            .ok_or("joint tail Official Mark tick scale overflow")?;
        let opening_mark = Interval::from_integer(cut.official_mark.exact_atoms()?)
            .div_positive(Interval::from_integer(exact_scale))?;
        let fixed_mark = cut.official_mark_risk
            .is_some_and(|risk| risk.variation == super::mark_risk::MarkVariation::ZERO)
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper;
        let mark_support = if fixed_mark { opening_mark } else { cut.mark_domain_ticks };
        let max_mark_atoms = mark_support
            .mul(Interval::from_integer(i128::from(cut.tick_atoms)))?
            .upper
            .ceil();
        if !max_mark_atoms.is_finite() || max_mark_atoms <= 0.0 {
            return Err("joint tail Mark support is not positive and finite".into());
        }
        if max_mark_atoms >= i64::MAX as f64 {
            return Err("joint tail Mark support exceeds native price precision".into());
        }
        let max_mark_atoms = i64::try_from(max_mark_atoms as i128)
            .map_err(|_| "joint tail Mark support overflow")?;
        let money_scale = 10_i128
            .checked_pow(u32::from(cut.contract.money_decimals))
            .ok_or("joint tail money scale overflow")?;
        let money_units = Interval::from_integer(money_scale);
        let maximum_position_margin = [-position_atoms, position_atoms]
            .into_iter()
            .map(|position| cut.contract.position_margin_at_mark(position, max_mark_atoms))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max()
            .unwrap_or(0);
        let money_seconds = |atoms, time: Interval| {
            Interval::from_integer(atoms).div_positive(money_units)?.mul(time)
        };
        let mut capital_seconds = money_seconds(maximum_position_margin, seconds)?;
        let mut maximum_capital_atoms = maximum_position_margin;
        for side in 0..2 {
            let signed_side = if side == 0 { 1 } else { -1 };
            let margin = |exposure: Option<(i64, u64)>| -> Result<i128> {
                let Some((price_ticks, lots)) = exposure else {
                    return Ok(0);
                };
                let lots = i64::try_from(lots)
                    .map_err(|_| "joint tail order size overflow")?;
                let quantity_atoms = lots
                    .checked_mul(cut.lot_atoms)
                    .ok_or("joint tail order quantity overflow")?;
                let price_atoms = price_ticks
                    .checked_mul(cut.tick_atoms)
                    .ok_or("joint tail order price overflow")?;
                let mut exposure_margin = 0_i128;
                for position in [-position_atoms, position_atoms] {
                    exposure_margin = exposure_margin.max(cut.contract.opening_order_margin(
                        position,
                        signed_side,
                        quantity_atoms,
                        price_atoms,
                    )?);
                }
                Ok(exposure_margin)
            };
            let [working, requested, deferred] = order_exposures[side];
            let permanent_margin = margin(working)?.max(margin(deferred)?);
            let side_margin = permanent_margin.max(margin(requested)?);
            maximum_capital_atoms = maximum_capital_atoms
                .checked_add(side_margin)
                .ok_or("joint tail capital overflow")?;
            let lease_ns = path.replacement_receipt_by_ns(side)
                .map_or(duration_ns, |receipt| receipt.min(stop_ns).saturating_sub(start_ns));
            let lease = Interval::from_integer(i128::from(lease_ns))
                .div_positive(Interval::point(1_000_000_000.0))?;
            // While the sent command is unresolved, its reservation can
            // add to the maximum over the old and any later activated order.
            capital_seconds = capital_seconds
                .add(money_seconds(permanent_margin, seconds)?)?
                .add(money_seconds(side_margin - permanent_margin, lease)?)?;
        }

        let zero = Interval::point(0.0);
        // Mark cash and fill edges telescope to terminal Mark on every
        // ordered path. Use the opening Mark from this exact node and
        // keep path variation in the separate risk component.
        let incoming_mark = if state.market == 0 || fixed_mark { opening_mark } else { cut.mark_domain_ticks };
        let lot_tick_value = Interval::from_integer(cut.contract.notional(cut.tick_atoms, cut.lot_atoms)?)
            .div_positive(money_units)?;
        let mut cash = if fixed_mark {
            zero
        } else {
            mark_support.sub(incoming_mark)?
                .mul(Interval::from_integer(i128::from(state.inventory)))?
                .mul(lot_tick_value)?
                .hull(zero)
        };
        let mut maker_notional_bound = zero;
        for (side, exposures) in order_exposures.iter().enumerate() {
            let signed_side = if side == 0 { 1 } else { -1 };
            let mut per_lot_cash = zero;
            let mut per_lot_notional = zero;
            let [working, requested, deferred] = *exposures;
            let requested = requested.filter(|_| !path.replacement_excluded(side));
            for (price_ticks, _) in [working, requested, deferred].into_iter().flatten() {
                let price_atoms = price_ticks
                    .checked_mul(cut.tick_atoms)
                    .ok_or("joint tail order price overflow")?;
                let notional = Interval::from_integer(cut.contract.notional(price_atoms, cut.lot_atoms)?)
                    .div_positive(money_units)?;
                per_lot_notional = per_lot_notional.hull(notional);
                let fee = maker_fee.split_lot(price_ticks)
                    .ok_or("joint tail Maker fee is outside its numeric domain")?;
                let execution_edge = mark_support
                    .sub(Interval::from_integer(i128::from(price_ticks)))?
                    .add(Interval::point(fill_price_residual.of_side(signed_side)))?
                    .mul(lot_tick_value)?
                    .scale(f64::from(signed_side))?
                    .sub(fee)?;
                per_lot_cash = per_lot_cash.hull(execution_edge);
            }
            let lots = Interval::from_integer(i128::from(path.remaining_fill_capacity(state, side)?));
            cash = cash.add(per_lot_cash.mul(lots)?)?;
            maker_notional_bound = maker_notional_bound.add(per_lot_notional.mul(lots)?)?;
        }

        if let Some(funding) = cut.funding_horizon {
            let position = Interval::from_integer(inventory_bounds[0])
                .hull(Interval::from_integer(inventory_bounds[1]));
            let notional_per_lot = mark_support.mul(lot_tick_value)?;
            // Schedule is published in reverse order. Apply the signed
            // cash support once per reachable settlement. Earlier work
            // settlement can leave this payment to the continuation.
            for settlement in funding.settlements.iter().rev() {
                if settlement.earliest_ns > stop_ns || settlement.latest_ns < start_ns
                    || state.last_funding_ns.is_some_and(|booked| settlement.latest_ns <= booked)
                {
                    continue;
                }
                let mut payment = position.mul(notional_per_lot)?.mul(settlement.rate)?.scale(-1.0)?;
                for lots in [lowest_inventory, highest_inventory] {
                    payment = payment.hull(
                        Interval::from_integer(i128::from(lots)).scale(settlement.cash.per_long_lot)?,
                    );
                }
                for &lots in settlement.cash.conditional_per_long_lot.keys() {
                    for neighbor in [lots.saturating_sub(1), lots, lots.saturating_add(1)] {
                        if (lowest_inventory..=highest_inventory).contains(&neighbor) {
                            payment = payment.hull(Interval::point(settlement.cash.at(neighbor)));
                        }
                    }
                }
                for lots in [lowest_inventory, highest_inventory] {
                    payment = payment.hull(Interval::point(settlement.cash.at(lots)));
                }
                let payment = if work_stop.is_none() && stop_ns == path.operating_end_ns
                    && start_ns < settlement.earliest_ns && settlement.latest_ns <= stop_ns
                {
                    payment
                } else {
                    payment.hull(zero)
                };
                cash = cash.add(payment)?;
            }
        }

        let mark_variance = if inventory_lots == 0 || !price_running_risk || max_seconds == 0.0 || fixed_mark
            || cut.mark_domain_ticks.lower == cut.mark_domain_ticks.upper
        {
            zero
        } else {
            let variation = cut
                .official_mark_risk
                .ok_or("joint tail lacks Official Mark variation evidence")?
                .variation;
            variation.validate()?;
            let covered = match variation.clock {
                super::mark_risk::MarkClock::LocalRenewalEstimate { .. } => {
                    return Err("Unknown: local Official Mark estimate lacks stopped-tail risk coverage".into());
                }
                super::mark_risk::MarkClock::Continuous { ticks_squared_per_second } =>
                    ticks_squared_per_second.mul(Interval::point(max_seconds))?,
                super::mark_risk::MarkClock::Discrete {
                    window_ns,
                    maximum_updates_per_window,
                    conditional_ticks_squared_per_update,
                } => {
                    // The closed support may intersect one more half-open
                    // evidence window than its length alone indicates.
                    let windows = duration_ns.div_ceil(window_ns.max(1)).saturating_add(1);
                    Interval::from_integer(i128::from(windows))
                        .mul(Interval::from_integer(i128::from(maximum_updates_per_window)))?
                        .mul(conditional_ticks_squared_per_update)?
                }
            };
            covered.add(variation.uncovered_review_ticks_squared.unwrap_or(zero))?
        };
        let risk_bound = lot_tick_value.square()?
            .mul(Interval::from_integer(i128::from(inventory_lots)).square()?)?
            .mul(mark_variance)?
            .upper;
        let value = super::reward::ValueVector {
            maker_notional: Interval::new(0.0, maker_notional_bound.upper.next_up())?,
            profit: cash,
            running_risk: Interval::new(0.0, risk_bound.next_up())?,
            resources: [
                Interval::new(0.0, deferred.iter().flatten().count() as f64)?,
                Interval::new(0.0, capital_seconds.upper.next_up())?,
            ],
        };
        value.validate()?;
        Ok(joint_fill::TailEconomics {
            value,
            max_legal_capital_atoms: maximum_capital_atoms,
        })
    }

    /// Row `index` with its event in [a, b) ⊂ its bucket: the point
    /// first-arrival mass of its own hazard there (with the row's published
    /// touch-outcome share of a trade, or up share of a shift) and the
    /// conditional time and price moments. The rows of a bucket share
    /// the integral (`InventoryReviewKernel::point_integrals`).
    fn row_piece(
        &mut self,
        index: usize,
        a: f64,
        b: f64,
        work: &mut dyn SolverWork,
    ) -> Result<PointRow> {
        let row = self
            .rows
            .get(index)
            .ok_or("review row outside the review")?;
        let (event, channel, measure) = (row.event, row.aggregate_channel, row.measure);
        let spread = self.touch.spread_ticks();
        let integrals = self
            .kernel
            .point_integrals(a, b, work)?
            .ok_or("Unknown: live review has no point hazards")?;
        let mut piece = match (event, channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => {
                let whole = integrals.row(
                    integrals
                        .channels
                        .get(channel)
                        .ok_or("review row channel outside the market law")?,
                    a,
                    b,
                )?;
                // The row's touch outcome keeps its published share.
                let share = measure
                    .and_then(|measure| {
                        self.kernel
                            .point_prices
                            .as_ref()
                            .and_then(|prices| prices.branch_mass.get(measure).copied())
                    })
                    .ok_or("Unknown: no joint law of the service quantity and its marks")?;
                whole.with_share(share)?
            }
            (EventTag::TouchShift { side, up }, _) => {
                let side_index = usize::from(side < 0);
                let up_share = if spread <= 1 {
                    0.0
                } else {
                    self.kernel
                        .point
                        .as_ref()
                        .map(|point| point.up_fraction[side_index])
                        .ok_or("Unknown: live review has no point hazards")?
                };
                let whole = integrals.row(&integrals.shifts[side_index], a, b)?;
                whole.with_share(if up { up_share } else { 1.0 - up_share })?
            }
            _ => return Err("review row lacks its event source".into()),
        };
        if let (Some(prices), Some(carry)) = (&self.kernel.point_prices, piece.price) {
            piece.price = Some(prices.price(&self.touch, row, carry.carried_ticks)?);
        }
        Ok(piece)
    }

    /// The review's step law as pieces for `keep_tail_bound`: each row's
    /// time bucket cut at the calendar nodes, each piece its exact point
    /// mass (normalized, `row_piece`), its upper end, the row's side of a
    /// touch change (bid 1, ask −1) and whether it is a trade.
    fn step_pieces(
        &mut self,
        calendar: &[f64],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<StepPiece>> {
        let mut steps = Vec::new();
        for index in 0..self.rows.len() {
            let row = &self.rows[index];
            let (event, support, whole, touch_changed) = (
                row.event,
                row.time_support_seconds,
                row.point,
                row.touch_changed,
            );
            let ends = |side: i8| match event {
                EventTag::TouchShift { side: shifted, .. } => shifted == side,
                EventTag::AggregateTrade { aggressor } => aggressor == -side && touch_changed,
                EventTag::Horizon => false,
            };
            let ends = [ends(-1), ends(1)];
            let mut points: Vec<f64> = calendar
                .iter()
                .copied()
                .filter(|&node| node > support.lower && node < support.upper)
                .collect();
            if event == EventTag::Horizon || points.is_empty() {
                steps.push(StepPiece {
                    mass: whole.probability,
                    upper: support.upper,
                    ends,
                });
                continue;
            }
            reserve_solver_items::<StepPiece>(work, points.len() + 1)?;
            points.push(support.lower);
            points.push(support.upper);
            points.sort_by(f64::total_cmp);
            points.dedup();
            for pair in points.windows(2) {
                let piece = self.row_piece(index, pair[0], pair[1], work)?;
                steps.push(StepPiece {
                    mass: piece.probability,
                    upper: pair[1],
                    ends,
                });
            }
        }
        let (at_deadline, arrivals) = steps.split_last_mut()
            .ok_or("Unknown: review has no tail step at the deadline")?;
        let arrived = self.arrival_mass(at_deadline.upper)?;
        let total = arrivals.iter().map(|step| step.mass).sum();
        Self::validate_live_arrival_mass(arrived, total)?;
        if total > 0.0 {
            for step in arrivals {
                step.mass = (step.mass / total) * arrived;
            }
        }
        Ok(steps)
    }

    /// The conditional price of row `index` at an event `elapsed` seconds
    /// after the cut (`PointPrices::price`, with the row's touch outcome).
    fn row_price(
        &self,
        index: usize,
        elapsed: f64,
        work: &mut dyn SolverWork,
    ) -> Result<PointPrice> {
        let row = self
            .rows
            .get(index)
            .ok_or("review row outside the review")?;
        let prices = self
            .kernel
            .point_prices
            .as_ref()
            .ok_or("Unknown: live review row lacks its conditional price response")?;
        work.charge(prices.beta.len())?;
        prices.price(&self.touch, row, prices.carried_at(elapsed))
    }

    /// The step's time law as it is published with the queue service law
    /// (`QueueTimeLaw`): each row's first-arrival hazard at any time of its
    /// bucket (its source's hazard, with the row's published touch-outcome
    /// share of a trade, or up share of a shift, as `row_piece` integrates
    /// it), the survival of the step, the row's price at any time
    /// (`row_price`: a constant of the row and the part the memory carries),
    /// and the row on which nothing happens by the horizon as an atom;
    /// normalized as `live_point_rows` normalizes the rows, row for row.
    /// The rows of every bucket of one source share its hazard, so the law
    /// is smooth across the buckets.
    fn time_law(&self) -> Result<QueueTimeLaw> {
        let point = self
            .kernel
            .point
            .as_ref()
            .ok_or("Unknown: queue review lacks its first-arrival hazards")?;
        let prices = self
            .kernel
            .point_prices
            .as_ref()
            .ok_or("Unknown: queue review row lacks its conditional price response")?;
        let total: f64 = self.rows.iter().map(|row| row.point.probability).sum();
        if !(total.is_finite() && total > 0.0) {
            return Err("Unknown: live review has no point probability mass".into());
        }
        let spread = self.touch.spread_ticks();
        let rows = self.rows
            .iter()
            .map(|row| -> Result<QueueTimeRow> {
                let quiet = || vec![0.0; point.beta.len()];
                let (baseline, coefficients, change_ticks, carried_ticks, atom) =
                    match (row.event, row.aggregate_channel) {
                        (EventTag::AggregateTrade { .. }, Some(channel))
                            if channel < point.baseline.len() =>
                        {
                            let measure = row.measure.ok_or(
                                "Unknown: no joint law of the service quantity and its marks",
                            )?;
                            let share = prices.branch_mass.get(measure).copied().ok_or(
                                "Unknown: no joint law of the service quantity and its marks",
                            )?;
                            let impact = prices
                                .branch_impact
                                .get(measure)
                                .ok_or("price response lacks the row's channel")?
                                .tail(0);
                            (
                                point.baseline[channel] * share,
                                point.coefficients[channel]
                                    .iter()
                                    .map(|value| value * share)
                                    .collect(),
                                impact,
                                0.0,
                                0.0,
                            )
                        }
                        (EventTag::TouchShift { side, up }, _) => {
                            let side_index = usize::from(side < 0);
                            let up_share = if spread <= 1 {
                                0.0
                            } else {
                                point.up_fraction[side_index]
                            };
                            let shift = ((row.bid_after_ticks + row.ask_after_ticks)
                                - (self.touch.bid_ticks + self.touch.ask_ticks))
                                as f64
                                / 2.0;
                            (
                                point.shift[side_index]
                                    * if up { up_share } else { 1.0 - up_share },
                                quiet(),
                                shift,
                                shift,
                                0.0,
                            )
                        }
                        (EventTag::Horizon, _) => {
                            (0.0, quiet(), 0.0, 0.0, row.point.probability / total)
                        }
                        _ => return Err("review row lacks its event source".into()),
                    };
                Ok(QueueTimeRow {
                    lower_seconds: row.time_support_seconds.lower,
                    baseline,
                    coefficients,
                    change_ticks,
                    carried_ticks,
                    atom,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let law = QueueTimeLaw {
            decays: point.beta.clone(),
            rate: point.baseline.iter().sum::<f64>() + point.shift[0] + point.shift[1],
            excitation: (0..point.beta.len())
                .map(|k| point.coefficients.iter().map(|row| row[k]).sum())
                .collect(),
            normalization: total,
            horizon: self
                .rows
                .iter()
                .map(|row| row.time_support_seconds.upper)
                .fold(0.0, f64::max),
            carried_decays: prices.beta.to_vec(),
            carried_base: -prices.base_ticks,
            carried: prices.carry_by_decay.clone(),
            price_response_version_sha256: self.kernel.price_response_version_sha256.clone()
                .ok_or("Unknown: queue reference lacks its price-response evidence version")?,
            rows,
        };
        Ok(law)
    }

    /// The command nodes of `rows` (those of `live_point_rows` or
    /// `live_point_rows_until`) under `clock` (final design §6: the delay
    /// integral on the nodes of the actual law, computed once and shared).
    pub(super) fn command_nodes(
        &mut self,
        clock: &super::fill::CommandClock<'_>,
        rows: &[LivePointRow],
        work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        reserve_solver_items::<(RowSource, f64, f64)>(work, rows.len())?;
        let frames: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.source,
                    row.support_lower_seconds,
                    row.support_upper_seconds,
                )
            })
            .collect();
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
        clock: &super::fill::CommandClock<'_>,
        rows: &[LivePointRow],
        work: &mut dyn SolverWork,
    ) -> Result<f64> {
        let receipts = clock.closed_post_refusals()?;
        let rejection = clock.post_rejection().share.upper;
        if rejection == 0.0 {
            return Ok(0.0);
        }
        let count = rows.len().saturating_add(receipts.len());
        work.charge(count.saturating_mul(1 + count.max(1).ilog2() as usize))?;
        reserve_solver_items::<(f64, f64)>(work, rows.len())?;
        let mut starts: Vec<_> = rows
            .iter()
            .map(|row| (row.support_lower_seconds, row.probability))
            .collect();
        starts.sort_unstable_by(|left, right| left.0.total_cmp(&right.0));
        let mut starts = starts.into_iter().peekable();
        let (mut from, mut review_mass, mut answered, mut bound) = (0.0, 0.0_f64, 0.0, 0.0_f64);
        for receipt in receipts {
            let outstanding = (rejection - answered).next_up().max(0.0);
            while let Some((seconds, probability)) =
                starts.next_if(|(seconds, _)| *seconds <= receipt.seconds)
            {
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
        &mut self,
        clock: &super::fill::CommandClock<'_>,
        rows: &[LivePointRow],
        age: f64,
        work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        if !(age.is_finite() && age >= 0.0) {
            return Err("command age is not a time".into());
        }
        reserve_solver_items::<(RowSource, f64, f64)>(work, rows.len())?;
        let frames: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.source,
                    row.support_lower_seconds,
                    row.support_upper_seconds,
                )
            })
            .collect();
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
        &mut self,
        clock: &super::fill::CommandClock<'_>,
        frames: &[(RowSource, f64, f64)],
        age: f64,
        work: &mut dyn SolverWork,
    ) -> Result<CommandNodes> {
        use super::fill::Life;
        let steps = clock.step_seconds();
        // The row time at which each step is reached: s_i − age.
        let points: Vec<f64> = steps.iter().map(|&step| step - age).collect();
        work.charge(frames.len().saturating_mul(steps.len().saturating_add(4)))?;
        // The four lives below: per row, at most four passes over an answer
        // law (`CommandClock::node`), each walking the steps once.
        work.charge(
            frames
                .len()
                .saturating_mul(16)
                .saturating_mul(clock.points().saturating_add(steps.len()).saturating_add(1)),
        )?;
        let mass = |integrals: &PointIntegrals, source: RowSource| -> Result<f64> {
            Ok(match source {
                RowSource::Channel(channel) => {
                    integrals
                        .channels
                        .get(channel)
                        .ok_or("review row channel outside the market law")?
                        .mass
                }
                RowSource::Shift(side) => {
                    integrals
                        .shifts
                        .get(side)
                        .ok_or("review row shift outside the market law")?
                        .mass
                }
                RowSource::Deadline | RowSource::Unresolved => {
                    return Err("the non-arrival row has no arrival mass".into());
                }
            })
        };
        // Per bucket (start, end): the cumulative integrals at each step
        // strictly inside it, and over the whole bucket.
        let mut buckets = std::collections::BTreeMap::new();
        let bucket_key = |start: f64, end: f64| (start.to_bits(), end.to_bits());
        for &(source, start, end) in frames {
            if matches!(source, RowSource::Deadline | RowSource::Unresolved) {
                continue;
            }
            let std::collections::btree_map::Entry::Vacant(bucket) =
                buckets.entry(bucket_key(start, end))
            else {
                continue;
            };
            reserve_solver_items::<((u64, u64), (Vec<(f64, PointIntegrals)>, PointIntegrals))>(
                work, 1,
            )?;
            let inside: Vec<f64> = points
                .iter()
                .copied()
                .filter(|&point| point > start && point < end)
                .collect();
            reserve_solver_items::<f64>(
                work,
                inside.len().saturating_mul(self.kernel.channels + 2),
            )?;
            let mut cumulative: Vec<(f64, PointIntegrals)> = Vec::with_capacity(inside.len());
            let mut running: Option<PointIntegrals> = None;
            let mut from = start;
            for &step in &inside {
                let piece = self
                    .kernel
                    .point_integrals(from, step, work)?
                    .ok_or("Unknown: live review has no point hazards")?;
                let total = match running.take() {
                    Some(sum) => sum.plus(&piece)?,
                    None => piece,
                };
                cumulative.push((step, total.clone()));
                running = Some(total);
                from = step;
            }
            let whole = self
                .kernel
                .point_integrals(start, end, work)?
                .ok_or("Unknown: live review has no point hazards")?;
            bucket.insert((cumulative, whole));
        }
        // P(τ ≥ s_i − age | row) per row, aligned with `steps`.
        reserve_solver_items::<f64>(work, frames.len().saturating_mul(steps.len()))?;
        let mut reached: Vec<Vec<f64>> = Vec::with_capacity(frames.len());
        for &(source, start, end) in frames {
            if matches!(source, RowSource::Deadline | RowSource::Unresolved) {
                if start != end {
                    return Err("the review deadline does not have a point time".into());
                }
                reached.push(Vec::new());
                continue;
            }
            let bucket = buckets.get(&bucket_key(start, end));
            let whole = match bucket {
                Some((_, whole)) => mass(whole, source)?,
                _ => 0.0,
            };
            let mut row = Vec::with_capacity(steps.len());
            for &step in &points {
                row.push(if step <= start {
                    1.0
                } else if step >= end || !(whole > 0.0) {
                    0.0
                } else {
                    let (cumulative, _) = bucket.ok_or("command node lost its bucket")?;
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
            reached
                .iter()
                .zip(frames)
                .map(|(row, &(source, _, end))| {
                    if matches!(source, RowSource::Deadline | RowSource::Unresolved) {
                        return clock.standing(life, age, end);
                    }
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
                        if at < steps.len() && steps[at] == step {
                            row[at]
                        } else {
                            0.0
                        }
                    })
                })
                .collect()
        };
        Ok(CommandNodes {
            lives: [
                nodes(Life::Posted),
                nodes(Life::Cancelling),
                nodes(Life::Amended),
                nodes(Life::AmendInFlight),
            ],
        })
    }

    fn live_row(
        &self,
        row: &StepRow,
        time_support_seconds: Interval,
        point: PointRow,
    ) -> Result<LivePointRow> {
        let aggressor = match row.event {
            EventTag::AggregateTrade { aggressor } => Some(aggressor),
            _ => None,
        };
        let price = point
            .price
            .ok_or("Unknown: live review row lacks its conditional price response")?;
        let prices = self.kernel.point_prices.as_ref()
            .ok_or("Unknown: live review row lacks its conditional price response")?;
        let representative = self.representative_potential_ticks.ok_or(
            "Unknown: live review row lacks its representative market potential",
        )?;
        let memory_offset_ticks = prices.memory_offset_at(point.elapsed_seconds) - representative;
        let memory_offset_ticks_bounds = prices
            .memory_offset_interval(time_support_seconds, representative)?
            .hull(Interval::point(memory_offset_ticks));
        // The Live row supplies price and queue coordinates only. Economic
        // risk is accumulated by the joint PathEconomics propagation, where
        // Official Mark changes are ordered against left-limit inventory.
        // Requiring a point variance here would reject bounded Mark clocks
        // and reintroduce the fixed-inventory proxy into the Live gate.
        if aggressor.is_some() && row.measure.is_none() {
            return Err("Unknown: no joint law of the service quantity and its marks".into());
        }
        Ok(LivePointRow {
            probability: point.probability,
            probability_bounds: point.probability_bounds,
            elapsed_seconds: point.elapsed_seconds,
            elapsed_seconds_bounds: point.elapsed_seconds_bounds,
            time_moment_bounds: point.time_moment_bounds,
            support_lower_seconds: time_support_seconds.lower,
            support_upper_seconds: time_support_seconds.upper,
            source: RowSource::of(row)?,
            at_deadline: row.event == EventTag::Horizon,
            aggressor,
            measure: row.measure.filter(|_| aggressor.is_some()),
            touch_changed: row.touch_changed,
            price_change_ticks: price.change_ticks,
            carried_ticks: price.carried_ticks,
            carried_ticks_bounds: point.carried_ticks_bounds
                .hull(Interval::point(price.carried_ticks)),
            memory_offset_ticks,
            memory_offset_ticks_bounds,
            bid_after_ticks: row.bid_after_ticks,
            ask_after_ticks: row.ask_after_ticks,
        })
    }

    fn normalize_live_arrivals(
        &self,
        rows: Vec<LivePointRow>,
        seconds: f64,
    ) -> Result<Vec<LivePointRow>> {
        Self::scale_live_arrivals(rows, self.arrival_mass(seconds)?)
    }

    fn arrival_mass(&self, seconds: f64) -> Result<f64> {
        let point = self.kernel.point.as_ref().ok_or("Unknown: live review has no point hazards")?;
        Ok(-(-point.compensator(seconds)).exp_m1())
    }

    /// Keep the analytic no-arrival atom. The quadrature only allocates
    /// arrival mass among its positive rows. It cannot change survival at
    /// the cutoff, or stand in for a missing allocation of positive mass.
    fn scale_live_arrivals(mut rows: Vec<LivePointRow>, arrived: f64) -> Result<Vec<LivePointRow>> {
        let total: f64 = rows.iter().filter(|row| !row.at_deadline).map(|row| row.probability).sum();
        Self::validate_live_arrival_mass(arrived, total)?;
        let enclosed = Interval::sum(
            rows.iter()
                .filter(|row| !row.at_deadline)
                .map(|row| row.probability_bounds),
        )?;
        if !enclosed.contains(arrived) {
            return Err("Unknown: live arrival mass lies outside its source enclosures".into());
        }
        if total > 0.0 {
            for row in rows.iter_mut().filter(|row| !row.at_deadline) {
                row.probability = (row.probability / total) * arrived;
                row.probability_bounds = row.probability_bounds
                    .hull(Interval::point(row.probability)).probability()?;
                row.time_moment_bounds = row.time_moment_bounds
                    .hull(Interval::point(row.probability * row.elapsed_seconds));
            }
        }
        Ok(rows)
    }

    fn validate_live_arrival_mass(arrived: f64, total: f64) -> Result<()> {
        if !(0.0..=1.0).contains(&arrived)
            || !(total.is_finite() && total >= 0.0)
        {
            return Err("Unknown: live review has no consistent arrival mass".into());
        }
        Ok(())
    }

    /// The service quantity law of `measure`, given its touch outcome.
    pub(super) fn service_pmf(&self, measure: usize) -> Result<&ServicePmf> {
        self.kernel
            .point_prices
            .as_ref()
            .and_then(|prices| prices.branch_service.get(measure))
            .ok_or_else(|| {
                "Unknown: no joint law of the service quantity and its marks for this row".into()
            })
    }

    /// The same law weighted by the class mark d(S) + ḡ(S)e, for
    /// convolutions over the trade's quantity.
    pub(super) fn impact_pmf(&self, measure: usize) -> Result<&ServicePmf> {
        self.kernel
            .point_prices
            .as_ref()
            .and_then(|prices| prices.branch_impact.get(measure))
            .ok_or_else(|| "Unknown: no conditional price response by quantity for this row".into())
    }

    /// Hawkes memory-potential jump conditional on the row's service and
    /// touch outcome.
    pub(super) fn memory_kick_pmf(&self, measure: usize) -> Result<&ServicePmf> {
        self.kernel
            .point_prices
            .as_ref()
            .and_then(|prices| prices.branch_memory_kick.get(measure))
            .ok_or_else(|| "Unknown: no conditional Hawkes memory mark for this row".into())
    }

    /// M̃ at the cut: mid + Ψ(L; h), ticks.
    pub(super) fn point_reference_ticks(&self) -> Result<f64> {
        self.kernel
            .point_prices
            .as_ref()
            .map(|prices| prices.reference_ticks)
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
    /// cycles are cut at (`CalendarRequest`) and its tables
    /// (`calendar_collocation`). The tables end at the first time, of the
    /// review's expected row time doubling to the horizon, at which every
    /// cycle's running mass is within the stop target
    /// (`model_cycle_running_bound`: the Keep phase by v less the flights'
    /// settling time, plus the Cancels never answered). Their time nodes
    /// are the collocation's (`CalendarGrid`: segments at the multiples of
    /// the review horizon whose atom still weighs more than the error
    /// target, Chebyshev–Lobatto points in logarithmic time on each). The
    /// order starts at the previous calendar's (8 without one) and is
    /// doubled, or the time quadrature's panels halved, whichever part of
    /// the error estimate is the larger, until the estimate summed over
    /// each cycle's positions is within the error target or the next solve
    /// does not fit: its memory (`calendar_solve_bytes`, admitted before it runs) or
    /// its work and time (the last measured solve scaled by the estimates'
    /// ratio). The last finished one is kept, with the estimate it reached
    /// (`QueueCalendar::reached`): a target not met is reported, the tables
    /// are never cut to meet it.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn queue_service_law(
        &mut self,
        in_flight_seconds: f64,
        removal: &super::model::QueueRemovalLaw,
        own_lots: i64,
        level_lots: [i64; 2],
        position_limits: [i64; 2],
        calendar: Option<CalendarRequest<'_>>,
        source: Option<&QueueServiceLaw>,
        execution: &ExecutionLaw,
        deadline: Option<std::time::Instant>,
        work: &mut dyn SolverWork,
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
        let settling = calendar.as_ref()
            .map(|_| cycle_settling(execution, in_flight_seconds))
            .transpose()?;
        if let Some(law) = self.queue_law.as_ref().filter(|law| {
            law.in_flight_seconds == in_flight_seconds
                && law.removal == removal
                && law.calendar.answers(calendar.as_ref())
                && law.calendar.0.as_ref().map(|law| law.inputs.settling) == settling
        }) {
            return Ok(std::sync::Arc::clone(law));
        }
        // The background caller creates this review at the representative
        // memory. Rows, continuous densities and running tails share it.
        let rows = self.live_point_rows(work)?;
        let expected_seconds = rows
            .iter()
            .map(|row| row.probability * row.elapsed_seconds)
            .sum();
        let events = rows
            .iter()
            .map(|row| QueueEventRow {
                probability: row.probability,
                elapsed_seconds: row.elapsed_seconds,
                support_upper_seconds: row.support_upper_seconds,
                price_change_ticks: row.price_change_ticks,
                carried_ticks: row.carried_ticks,
                trade: row.aggressor.zip(row.measure),
                touch_changed: row.touch_changed
                    || row.bid_after_ticks != self.touch.bid_ticks
                    || row.ask_after_ticks != self.touch.ask_ticks,
                shift: if row.bid_after_ticks != self.touch.bid_ticks {
                    Some((1, row.bid_after_ticks > self.touch.bid_ticks))
                } else if row.ask_after_ticks != self.touch.ask_ticks {
                    Some((-1, row.ask_after_ticks < self.touch.ask_ticks))
                } else {
                    None
                },
            })
            .collect();
        let prices = self.kernel.point_prices.as_ref()
            .ok_or("Unknown: queue review lacks conditional trade marks")?;
        let marked_service = QueueMarkedService {
            service: prices.branch_service.to_vec(),
            impact: prices.branch_impact.to_vec(),
            absolute_impact: prices.branch_abs_impact.to_vec(),
        };
        let law = QueueServiceLaw {
            market_parameters_sha256: self.market_parameters_sha256.clone(),
            expected_seconds,
            events,
            time: self.time_law()?,
            marked_service: Some(marked_service),
            in_flight_seconds,
            removal,
            calendar: QueueCalendar::default(),
            continuation: SolvedContinuation::default(),
        };
        let mut law = law;
        law.validate()?;
        // The tables without the calendar's, to the displayed depth.
        let covered_by_source = source.is_some_and(|source| {
            source.continuation.get().is_some_and(|held| {
                (0..2).all(|side| held.sides[side].covers(position_limits[side]))
            }) && law.inherit_cover(source)
        });
        // A previous budget stop alone must not suppress this request's
        // first solve. Inherit early only when the actual table covers it.
        Self::solve_queue_continuation(&law, law.removal.position_limits, deadline, false, work)?;
        if !covered_by_source && let Some(source) = source {
            law.inherit_cover(source);
        }
        if let Some((request, settling)) = calendar.zip(settling) {
            if !(request.horizon.is_finite() && request.horizon > 0.0)
                || !(request.stop_target.is_finite() && request.stop_target > 0.0)
                || request
                    .refine
                    .is_some_and(|target| !(target.is_finite() && target > 0.0))
                || request
                    .reads
                    .iter()
                    .flat_map(|ranges| ranges.iter())
                    .any(|&(first, last)| !(1 <= first && first <= last))
            {
                return Err("invalid calendar request".into());
            }
            let target = request.refine.unwrap_or(request.stop_target);
            if let Some(previous) = request.previous
                .filter(|previous| previous.answers(Some(&request)))
                && let Some(previous_law) = &previous.0
                && previous_law.reached.get().is_some_and(|&(error, _, _)| error <= target)
            {
                work.charge(self.rows.len())?;
                if previous_law.inputs.matches(self, &law, settling) {
                    // The published calendar already owns its tables. This
                    // allocation only installs another handle to them.
                    reserve_solver_items::<QueueServiceLaw>(work, 1)?;
                    law.calendar = previous.clone();
                    let law = std::sync::Arc::new(law);
                    self.queue_law = Some(std::sync::Arc::clone(&law));
                    eprintln!("queue calendar: reused {} nodes from the source request", law.calendar.seconds().len());
                    return Ok(law);
                }
            }
            reserve_solver_items::<CalendarInputs>(work, 1)?;
            reserve_solver_items::<u8>(
                work,
                law.market_parameters_sha256.len() + law.time.price_response_version_sha256.len(),
            )?;
            let inputs = std::sync::Arc::new(CalendarInputs {
                market_version: law.market_parameters_sha256.clone(),
                response_version: law.time.price_response_version_sha256.clone(),
                touch_ticks: [self.touch.bid_ticks, self.touch.ask_ticks],
                rows: self.rows.clone(),
                hazards: self.kernel.point.clone(),
                prices: self.kernel.point_prices.clone(),
                in_flight_seconds,
                removal,
                settling,
            });
            let reads = [request.reads[0].to_vec(), request.reads[1].to_vec()];
            // The last time: the first of the review's expected row time
            // doubling to the horizon at which every cycle's running mass
            // is within the stop target (each step then holds about as many
            // of the step's events as all those below it).
            let mut candidates = Vec::new();
            let mut node = law.expected_seconds;
            while node.is_finite() && node > 0.0 && node < request.horizon {
                candidates.push(node);
                node *= 2.0;
            }
            candidates.push(request.horizon);
            reserve_solver_items::<f64>(work, candidates.len().saturating_mul(4))?;
            let running =
                self.model_cycle_running_bound(execution, in_flight_seconds, &candidates, work)?;
            let last = running
                .iter()
                .position(|&left| left <= request.stop_target)
                .map_or(request.horizon, |at| candidates[at]);
            // The segments: a step on which nothing happens by the review
            // horizon H is an atom of the time law, which leaves a jump of
            // the tables' slope at every multiple kH, weighted by the
            // atom's mass to the k: a segment ends at each whose weight is
            // above the error target.
            let base_breaks = law.time.with(&law.events, law.expected_seconds, |time| {
                let mut breaks = vec![0.0];
                let atom = time.atoms.iter().map(|atom| atom.mass).fold(0.0, f64::max);
                let (mut weight, mut at) = (atom, time.horizon);
                while weight > target && at < last {
                    breaks.push(at);
                    weight *= atom;
                    at += time.horizon;
                }
                breaks.push(last);
                Ok(breaks)
            })?;
            let base_breaks: std::sync::Arc<[f64]> = base_breaks.into();
            let previous = request.previous.and_then(|calendar| calendar.0.as_ref());
            let mut breaks = base_breaks.to_vec();
            if let Some(previous) = previous.filter(|previous| {
                previous.grid.scale.to_bits() == law.expected_seconds.to_bits()
                    && previous.reached.get().is_some_and(|&(error, _, _)| error.sqrt() > target)
            }) {
                // A warm grid may add at most one grid's worth of segments
                // to the first attempt. Only carry subdivisions of identical
                // base intervals, including their atom and horizon boundaries.
                let inherited = previous.grid.breaks.iter().copied().filter(|&point| {
                    let at = base_breaks.partition_point(|&boundary| boundary < point);
                    if at == 0 || at == base_breaks.len() || base_breaks[at] == point {
                        return false;
                    }
                    previous.base_breaks.windows(2).any(|pair| {
                        pair == &base_breaks[at - 1..=at]
                    })
                }).take(base_breaks.len() - 1);
                breaks.extend(inherited);
                breaks.sort_by(f64::total_cmp);
            }
            // A renewed calendar starts at the previous one's order and
            // panels, and a step below where that one reached its own
            // target with room: the estimate falls geometrically in the
            // order, so half the order has about its square root, and the
            // order is halved when that is within this target (the panels
            // likewise, when the quadrature's part alone is). The loop
            // below still doubles it again if the estimate asks for it.
            let (mut order, mut halvings) = previous.map_or((8, 0), |previous| {
                let (mut order, mut halvings) = (previous.grid.order, previous.grid.halvings);
                if let Some(&(reached, _, quadrature)) = previous.reached.get() {
                    if order >= 16 && reached.sqrt() <= target {
                        order /= 2;
                    }
                    if halvings > 0 && quadrature.sqrt() <= target {
                        halvings -= 1;
                    }
                }
                (order, halvings)
            });
            let mut kept: Option<std::sync::Arc<CalendarLaw>> = None;
            let (mut rounds, mut stopped) = (0_usize, "the error bound within the target");
            // The last solve's measured cost against its estimate.
            let mut measured: Option<(f64, f64, std::time::Duration)> =
                previous.and_then(|previous| previous.cost.get().copied());
            loop {
                let grid =
                    CalendarGrid::new(law.expected_seconds, breaks.clone(), order, halvings)?;
                let seconds = grid.seconds();
                reserve_solver_items::<f64>(work, seconds.len().saturating_mul(4))?;
                // Per node, the bound on a model cycle still running, and on
                // the Keep phase itself by v, per side.
                if seconds.is_empty() || seconds.iter().any(|&v| !(v.is_finite() && v > 0.0))
                    || seconds.windows(2).any(|pair| pair[0] >= pair[1])
                {
                    return Err("cycle running bound times are not increasing positive seconds".into());
                }
                let steps = self.step_pieces(&seconds, work)?;
                work.charge(
                    seconds
                        .len()
                        .saturating_mul(steps.len())
                        .saturating_mul(16 * f64::MANTISSA_DIGITS as usize),
                )?;
                let running = running_bounds(&steps, &seconds, settling.0, settling.1);
                let keep_tails: Vec<[f64; 2]> = seconds
                    .iter()
                    .map(|&v| {
                        [
                            keep_tail_bound(&steps, -1, v),
                            keep_tail_bound(&steps, 1, v),
                        ]
                    })
                    .collect();
                // The solve's memory, admitted before it runs, beside the
                // last finished calendar still held (`calendar_solve_bytes`).
                let held = kept.as_ref().map_or(0, |kept| {
                    self.calendar_solve_bytes(in_flight_seconds, kept.seconds.len(), request.need)
                });
                let bytes = self
                    .calendar_solve_bytes(in_flight_seconds, seconds.len(), request.need)
                    .saturating_add(held);
                // Its work and time, from the last solve's measured cost
                // scaled by the estimates' ratio (`queue_continuation_work`).
                let estimate = self
                    .queue_continuation_work(
                        in_flight_seconds,
                        seconds.len(),
                        request.need,
                        released,
                        own_lots,
                        level_lots,
                    )
                    .unwrap_or(f64::INFINITY)
                    * f64::from(1_u32 << halvings.min(31));
                // The first solve runs whatever it takes, on the solve's own
                // budget (the values near a boundary need a calendar, and a
                // stage's share of the time may be none at all). Every later
                // one has to fit, by the last measured solve scaled to it,
                // the work left and the time left: the stage's deadline, or
                // without one the solve's own.
                let first = rounds == 0;
                let affordable = first
                    || measured.is_none_or(|(charged, estimated, took)| {
                        let scale = estimate / estimated;
                        let left = deadline
                            .map(|end| end.saturating_duration_since(std::time::Instant::now()))
                            .or_else(|| work.time_left());
                        charged * scale <= work.remaining() as f64
                            && left.is_none_or(|left| {
                                took.mul_f64(scale.min(f64::from(u32::MAX))) <= left
                            })
                    });
                if !affordable {
                    stopped = "the next solve's work or time";
                    break;
                }
                match reserve_solver_buffers(work, &[(bytes, 1)]) {
                    Ok(()) => {}
                    Err(reason) if super::inventory::solver_resource_exhausted(&reason) => {
                        stopped = "the next solve's memory";
                        break;
                    }
                    Err(reason) => return Err(reason),
                }
                let attempt = std::sync::Arc::new(CalendarLaw {
                    inputs: inputs.clone(),
                    horizon: request.horizon,
                    need: request.need,
                    stop_target: request.stop_target,
                    refine: request.refine,
                    reads: reads.clone(),
                    base_breaks: base_breaks.clone(),
                    grid,
                    seconds,
                    keep_tails,
                    running,
                    reached: std::sync::OnceLock::new(),
                    cost: std::sync::OnceLock::new(),
                    solved: SolvedContinuation::default(),
                });
                law.calendar = QueueCalendar(Some(std::sync::Arc::clone(&attempt)));
                let (before, started) = (work.remaining(), std::time::Instant::now());
                rounds += 1;
                let solved = match Self::solve_queue_continuation(
                    &law,
                    request.need,
                    if first { None } else { deadline },
                    true,
                    work,
                ) {
                    Ok(solved) => solved,
                    Err(reason) if super::inventory::solver_resource_exhausted(&reason) => {
                        stopped = "the solver's resources inside a solve";
                        break;
                    }
                    Err(reason) => return Err(reason),
                };
                let covered = (0..2).all(|side| {
                    solved.sides[side].covers(request.need[side])
                        && solved.sides[side]
                            .calendar
                            .as_ref()
                            .is_some_and(|tables| tables.positions as i64 >= request.need[side])
                });
                if solved.ended_by_budget || !covered {
                    stopped = "a solve that ended short of its positions";
                    break;
                }
                measured = Some((
                    before.saturating_sub(work.remaining()) as f64,
                    estimate,
                    started.elapsed(),
                ));
                let _ = attempt.cost.set(measured.unwrap_or_default());
                // The bound reached: a cycle's law at any time (its order
                // resting with k lots filled, filled, or ended by an own-side
                // change) is read from the laws of the lots at its positions,
                // so it errs by at most the sum over them of the lots' bounds
                // (filled, ended by an improving or a receding change; each
                // the larger of the truncated law's and the whole law's);
                // the largest over the cycles (without their ranges, every
                // position to `need` alone), and the bounds' parts.
                let (mut reached, mut defect, mut quadrature) = (0.0_f64, 0.0_f64, 0.0_f64);
                reserve_solver_items::<f64>(work, breaks.len() - 1)?;
                let mut segment_defects = vec![0.0_f64; breaks.len() - 1];
                let mut unresolved = 0_usize;
                for (index, side) in solved.sides.iter().enumerate() {
                    let tables = side
                        .calendar
                        .as_ref()
                        .ok_or("queue continuation lost its calendar tables")?;
                    let need = usize::try_from(request.need[index].max(0))
                        .map_err(|_| "calendar position overflow")?;
                    work.charge(
                        need.saturating_mul(2 * CAL_KINDS)
                            .saturating_add(reads[index].len()),
                    )?;
                    reserve_solver_items::<f64>(work, need + 1)?;
                    // Σ over the positions up to each of its lot's bound.
                    let mut summed = Vec::with_capacity(need + 1);
                    summed.push(0.0_f64);
                    let mut single = 0.0_f64;
                    for x in 1..=need {
                        let (error, limit_error) = tables.error(x as i64)?;
                        let lot: f64 = [CAL_FILL, CAL_IMPROVE, CAL_RECEDE]
                            .iter()
                            .map(|&kind| error[kind].max(limit_error[kind]))
                            .sum();
                        single = single.max(lot);
                        summed.push(summed[x - 1] + lot);
                    }
                    reached = reached.max(if reads[index].is_empty() {
                        single
                    } else {
                        reads[index]
                            .iter()
                            .map(|&(first, upper)| {
                                let (first, upper) = (
                                    (first.max(1) as usize).min(need + 1),
                                    (upper.max(0) as usize).min(need),
                                );
                                if first <= upper {
                                    summed[upper] - summed[first - 1]
                                } else {
                                    0.0
                                }
                            })
                            .fold(0.0, f64::max)
                    });
                    defect = defect.max(tables.defect);
                    quadrature = quadrature.max(tables.quadrature + tables.left_out);
                    for (segment, &error) in segment_defects.iter_mut().zip(&tables.segment_defects) {
                        *segment = segment.max(error);
                    }
                    unresolved += tables.unresolved;
                }
                // Against the last finished calendar, at its own nodes: how
                // far its tables moved, and by how much that is past the
                // two bounds together (zero: its bound held against this
                // solve).
                let (mut moved, mut past) = (0.0_f64, 0.0_f64);
                if let Some(before) = kept.as_ref().and_then(|kept| kept.solved.get()) {
                    for (index, side) in solved.sides.iter().enumerate() {
                        let (Some(now), Some(then)) = (
                            side.calendar.as_ref(),
                            before.sides[index].calendar.as_ref(),
                        ) else {
                            continue;
                        };
                        let whole = [(1, request.need[index])];
                        let ranges: &[(i64, i64)] = if reads[index].is_empty() {
                            &whole
                        } else {
                            &reads[index]
                        };
                        for &(first, upper) in ranges {
                            work.charge(
                                ((upper - first + 1).max(0) as usize)
                                    .saturating_mul(then.seconds().len())
                                    .saturating_mul(now.grid.order + 1)
                                    .saturating_mul(CAL_KINDS),
                            )?;
                            for x in first..=upper.min(request.need[index]) {
                                let (bound, earlier) = (now.error(x)?.0, then.error(x)?.0);
                                for (g, &v) in then.seconds().iter().enumerate() {
                                    let (new, old) = (now.at(v, x)?, then.node(g + 1, x)?);
                                    for kind in [CAL_FILL, CAL_IMPROVE, CAL_RECEDE] {
                                        let off = (new[kind] - old[kind]).abs();
                                        moved = moved.max(off);
                                        past = past.max(off - bound[kind] - earlier[kind]);
                                    }
                                }
                            }
                        }
                    }
                }
                // Tables that moved past the two estimates together show
                // that one of the two did not hold: this solve's cycles are
                // then taken as unknown to their whole mass.
                if past > 0.0 {
                    unresolved += 1;
                    reached = reached.max(1.0);
                }
                let _ = attempt.reached.set((reached, defect, quadrature));
                let segments = attempt.grid.segments();
                eprintln!(
                    "queue calendar: {segments} segments, order {order}, panels halved {halvings} times: error estimate {reached:.3e} (defect {defect:.3e}, time quadrature {quadrature:.3e}; {unresolved} tables of a position without a bound between their nodes), the last solve's tables moved by {moved:.3e} ({past:.3e} past the two bounds), {:.2} s",
                    started.elapsed().as_secs_f64()
                );
                kept = Some(attempt);
                if reached <= target {
                    break;
                }
                // Prefer local refinement for an isolated interpolation defect.
                if quadrature >= defect {
                    halvings += 1
                } else if !split_calendar_defect(&mut breaks, &segment_defects, law.expected_seconds) {
                    order *= 2;
                }
            }
            // The last finished calendar; without one, the last attempt
            // (its tables end where the budget did: Unknown past them).
            if let Some(kept) = kept {
                law.calendar = QueueCalendar(Some(kept));
            }
            eprintln!(
                "queue calendar: {} nodes to {:.3} s ({} segments), reached {:?} (an empirical estimate, no certificate) for the error target {target:.3e}, {rounds} solves, stopped by {stopped}",
                law.calendar.seconds().len(),
                law.calendar.seconds().last().copied().unwrap_or(0.0),
                law.calendar.0.as_ref().map_or(0, |calendar| calendar.grid.segments()),
                law.calendar.reached()
            );
        }
        let law = std::sync::Arc::new(law);
        self.queue_law = Some(std::sync::Arc::clone(&law));
        Ok(law)
    }

    /// Restore the plain law captured by this reference before its calendar request.
    pub(crate) fn restore_reference_queue_law(&mut self, plain: Option<std::sync::Arc<QueueServiceLaw>>) {
        self.queue_law = plain;
    }

    /// The queue continuation held with `law`, without solving anything
    /// (#407 K7: the decision worker reads what is held and names what it
    /// lacks). None when no table was ever solved for this law. A held
    /// table may end before a position the cut needs: each side's
    /// `covered_to` says where, the reader omits what lies past it and
    /// asks for it with `request_queue_cover`. The completed limits and
    /// table are read together for the entire decision.
    pub(crate) fn queue_continuation_held(
        &self,
        law: &QueueServiceLaw,
    ) -> Result<(Option<std::sync::Arc<QueueContinuationLaw>>, [i64; 2])> {
        if law.market_parameters_sha256 != self.market_parameters_sha256 {
            return Err("Unknown: queue service law belongs to another market law".into());
        }
        Ok(law.continuation.state())
    }

    /// The positions (ask, bid) a reader of the held table lacked: kept
    /// with the law until `queue_continuation_requested` solves to them.
    pub(crate) fn request_queue_cover(&self, law: &QueueServiceLaw, need: [i64; 2]) {
        law.continuation.request(need);
    }

    /// The held table solved to the deepest positions its readers asked for
    /// (`request_queue_cover`), for the thread that owns the solves (the
    /// Learner's stage, not the decision worker): the held one when it
    /// already covers them or a solve to them already ended at its budget.
    pub(crate) fn queue_continuation_requested(
        law: &QueueServiceLaw,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        Self::solve_queue_continuation(law, law.continuation.requested(), None, false, work)
    }

    /// Solve queue coverage with the law's calendar tables (`QueueCalendar`)
    /// for the reference's cycles: held in the
    /// calendar's own slot, to the positions `need` only (a node at x reads
    /// the positions up to x, never deeper ones). Without a calendar it is
    /// the plain one.
    pub(crate) fn queue_continuation_calendar(
        &self,
        law: &QueueServiceLaw,
        need: [i64; 2],
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        if law.market_parameters_sha256 != self.market_parameters_sha256 {
            return Err("Unknown: queue service law belongs to another market law".into());
        }
        Self::solve_queue_continuation(law, need, None, law.calendar.0.is_some(), work)
    }

    fn solve_queue_continuation(
        law: &QueueServiceLaw,
        need: [i64; 2],
        deadline: Option<std::time::Instant>,
        calendar: bool,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<QueueContinuationLaw>> {
        let slot = match &law.calendar.0 {
            Some(held) if calendar => &held.solved,
            _ => &law.continuation,
        };
        let (held, attempted) = slot.state();
        if let Some(solved) = held
            .as_ref()
            .filter(|solved| (0..2).all(|side| solved.sides[side].covers(need[side])))
        {
            return Ok(std::sync::Arc::clone(solved));
        }
        // A deeper solve already finished for this law and ended where the
        // budget did: solving it again from x = 1 would end there again.
        if let Some(solved) = held
            .as_ref()
            .filter(|_| (0..2).all(|side| need[side] <= attempted[side]))
        {
            return Ok(std::sync::Arc::clone(solved));
        }
        if law.events.is_empty() {
            return Err(
                "Unknown: the published queue service law lacks the rows of its queue continuation"
                    .into(),
            );
        }
        let mut removal = law.removal;
        for side in 0..2 {
            // The calendar's tables run to the positions asked for; the
            // others to the displayed depth at least.
            let floor = if calendar {
                0
            } else {
                removal.position_limits[side]
            };
            removal.position_limits[side] = floor.max(need[side]).max(
                held.as_ref()
                    .map_or(0, |solved| solved.sides[side].positions as i64),
            );
        }
        let started = std::time::Instant::now();
        let budget = work.remaining();
        let marks = law.marked_service.as_ref()
            .ok_or("Unknown: the published queue law lacks its conditional trade marks")?;
        // The rows carry the live measures (channel and touch outcome).
        let held_calendar = law.calendar.0.as_ref().filter(|_| calendar);
        // The whole Keep law is the limit of the lot's law under the law's
        // own time law (`QueueServiceLaw::time`).
        let mut solved = law.time.with(&law.events, law.expected_seconds, |time| {
            queue_continuation(
                &law.events,
                time,
                law.in_flight_seconds,
                held_calendar.is_some(),
                &marks.service,
                &marks.impact,
                &marks.absolute_impact,
                &removal,
                deadline,
                work,
            )
        })?;
        let uncut_work = budget.saturating_sub(work.remaining());
        // The calendar tables of each side on the law's grid, from this
        // review's own time law (the review that built the law). The ask
        // ends by its share of the time left, as the base continuation does.
        if let Some(held) = held_calendar {
            let limits = removal.position_limits;
            let tables = law.time.with(&law.events, held.grid.scale, |time| {
                let began = std::time::Instant::now();
                let share = limits[0].max(1) as f64 / (limits[0].max(1) + limits[1].max(1)) as f64;
                [-1_i8, 1]
                    .iter()
                    .enumerate()
                    .map(|(index, &side)| {
                        let end = deadline.map(|end| {
                            if index == 0 {
                                began + end.saturating_duration_since(began).mul_f64(share)
                            } else {
                                end
                            }
                        });
                        let mut tables = calendar_collocation(
                            side,
                            false,
                            &law.events,
                            time,
                            &held.grid,
                            &marks.service,
                            &marks.impact,
                            &marks.absolute_impact,
                            &removal,
                            limits[index],
                            end,
                            work,
                        )?;
                        tables.keep_tails =
                            held.keep_tails.iter().map(|tails| tails[index]).collect();
                        Ok(tables)
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            for (index, tables) in tables.into_iter().enumerate() {
                eprintln!(
                    "queue calendar: {} tables of {} positions and {} nodes hold {:.1} MiB for their readers (of them the whole law by row {:.1} MiB)",
                    if index == 0 { "ask" } else { "bid" },
                    tables.positions,
                    tables.seconds.len(),
                    tables.bytes() as f64 / 1048576.0,
                    (tables.by_row.len() * 8) as f64 / 1048576.0
                );
                solved.ended_by_budget |= (tables.positions as i64) < limits[index];
                std::sync::Arc::get_mut(&mut solved.sides[index])
                    .ok_or("new queue continuation side is already shared")?
                    .calendar = Some(tables);
            }
            solved.calendar = std::iter::once(0.0)
                .chain(held.seconds.iter().copied())
                .collect();
        }
        let charged = budget.saturating_sub(work.remaining());
        static LAST_LOG_SECONDS: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let now_seconds = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |time| time.as_secs());
        if calendar
            || now_seconds
                .saturating_sub(LAST_LOG_SECONDS.load(std::sync::atomic::Ordering::Relaxed))
                >= 60
        {
            LAST_LOG_SECONDS.store(now_seconds, std::sync::atomic::Ordering::Relaxed);
            eprintln!(
                "queue continuation: positions ask {} bid {}, own-touch change per event ask {:?} bid {:?} (improve, recede), {} in-flight windows to {:.4} s, {} calendar nodes, solve {:.2} ms, work {charged} (positions' convolutions {}, uncut and window reads {}, calendar tables {})",
                solved.sides[0].positions,
                solved.sides[1].positions,
                solved.sides[0].ends,
                solved.sides[1].ends,
                solved.windows.len() - 1,
                law.in_flight_seconds,
                solved.calendar.len() - 1,
                started.elapsed().as_secs_f64() * 1e3,
                solved.work_parts[0],
                solved.work_parts[1],
                charged.saturating_sub(uncut_work)
            );
        }
        Ok(slot.install(std::sync::Arc::new(solved), removal.position_limits))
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
        &mut self,
        execution: &ExecutionLaw,
        in_flight_seconds: f64,
        seconds: &[f64],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        if seconds.iter().any(|v| !(v.is_finite() && *v > 0.0))
            || seconds.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("cycle running bound times are not increasing positive seconds".into());
        }
        if seconds.is_empty() {
            return Ok(Vec::new());
        }
        let clock = super::fill::CommandClock::of(execution);
        let (settled, tail_seconds) = clock.post_answer_clock()?;
        // The clock is read at its own retained points, where the thinning
        // is zero (R is thinned once); the resolution of the evidence behind
        // it (the sketches' gaps and the unrolled remainder) stays there
        // (`ConfirmationLatencyLaw`).
        let discretization = clock.resolution()?[0];
        // The splits a: the cut (nothing settled) and the clock's points,
        // each with its bound on P(s_P > a).
        let mut splits: Vec<(f64, f64)> = std::iter::once((0.0, 1.0))
            .chain(settled.iter().map(|point| {
                (
                    point.seconds,
                    (1.0 - point.point + discretization).clamp(0.0, 1.0),
                )
            }))
            .collect();
        // Past the clock's last point a_L the mass m left unsettled has a
        // mean settlement time within `tail_seconds` from the cut
        // (`ConfirmationLatencyLaw::answered_tail_seconds`), so by Markov's
        // inequality P(s_P > a) ≤ m · tail / a for a > a_L. The split there
        // is v − u for u the asked time below v, whose model bound is
        // computed anyway.
        if let (Some(tail), Some(&(last, remainder))) = (tail_seconds, splits.last()) {
            let beyond: Vec<f64> = seconds
                .windows(2)
                .map(|pair| pair[1] - pair[0])
                .filter(|&a| a > last)
                .collect();
            work.charge(beyond.len())?;
            reserve_solver_items::<(f64, f64)>(work, beyond.len())?;
            splits.extend(
                beyond
                    .into_iter()
                    .map(|a| (a, remainder * (tail / a).min(1.0))),
            );
        }
        // The model bound at every shifted time v − a > 0, once each.
        let count = seconds.len().saturating_mul(splits.len());
        work.charge(count)?;
        reserve_solver_items::<(f64, f64)>(work, count)?;
        let mut shifted: Vec<f64> = seconds
            .iter()
            .flat_map(|&v| splits.iter().map(move |&(a, _)| v - a))
            .filter(|&time| time > 0.0)
            .collect();
        shifted.sort_unstable_by(f64::total_cmp);
        shifted.dedup();
        let model = self.model_cycle_running_bound(execution, in_flight_seconds, &shifted, work)?;
        let model_at = |time: f64| -> f64 {
            if time <= 0.0 {
                1.0
            } else {
                shifted
                    .binary_search_by(|probe| probe.total_cmp(&time))
                    .map_or(1.0, |at| model[at])
            }
        };
        let mut least = 1.0_f64;
        Ok(seconds
            .iter()
            .map(|&v| {
                let bound = splits
                    .iter()
                    .filter(|&&(a, _)| a < v)
                    .map(|&(a, unsettled)| unsettled + model_at(v - a))
                    .fold(1.0_f64, f64::min);
                least = least.min(bound.clamp(0.0, 1.0));
                least
            })
            .collect())
    }

    /// The model cycle's part of `cycle_running_bound`: from its Post, its
    /// Keep phase not over by v less the flights' settling time, or its
    /// Cancel never answered. The calendar's stop node reads it: the
    /// truncation's own error carries the real order's difference
    /// (`TruncationError` (5)). The whole cycles' read window reads it too
    /// (`calendar::CycleWindow`): the cycle of `ReferenceCycle::rows` from
    /// the order's entry, the Post's answer delay read apart (`PostDelay`).
    pub(crate) fn model_cycle_running_bound(
        &mut self,
        execution: &ExecutionLaw,
        in_flight_seconds: f64,
        seconds: &[f64],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        if seconds.iter().any(|v| !(v.is_finite() && *v > 0.0))
            || seconds.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("cycle running bound times are not increasing positive seconds".into());
        }
        if seconds.is_empty() {
            return Ok(Vec::new());
        }
        let (settling, unanswered) = cycle_settling(execution, in_flight_seconds)?;
        let steps = self.step_pieces(seconds, work)?;
        work.charge(
            seconds
                .len()
                .saturating_mul(steps.len())
                .saturating_mul(8 * f64::MANTISSA_DIGITS as usize),
        )?;
        reserve_solver_items::<f64>(work, seconds.len())?;
        Ok(running_bounds(&steps, seconds, settling, unanswered))
    }

    /// The two parts of `model_cycle_running_bound` at each time of
    /// `seconds`, apart, for a reader that integrates the tail
    /// (`calendar`'s mean age of a cycle's end): (chernoff, rate,
    /// unanswered).
    /// - `chernoff`: the Keep phase not over by v less the flights'
    ///   settling time, the larger side's `keep_tail_bound`;
    /// - `rate`: a θ > 0 with P(the Keep phase not over by s) ≤ chernoff ·
    ///   e^{−θ(s − v)} for every s ≥ v, so ∫_v^∞ of that tail is at most
    ///   chernoff/rate: the lesser of the two sides' Chernoff θ at v (each
    ///   side's inequality holds at its own fixed θ for every time, and the
    ///   larger side's bound at v bounds both). Zero where a side has no
    ///   bound below one: then nothing bounds the integral.
    /// - `unanswered`: the Cancels never answered, a share that does not
    ///   decay; the same at every time.
    /// The running bound is min over the earlier times of
    /// clamp(chernoff + unanswered, 0, 1).
    pub(crate) fn model_cycle_tail_parts(
        &mut self,
        execution: &ExecutionLaw,
        in_flight_seconds: f64,
        seconds: &[f64],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<(f64, f64, f64)>> {
        if seconds.iter().any(|v| !(v.is_finite() && *v > 0.0))
            || seconds.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("cycle running bound times are not increasing positive seconds".into());
        }
        if seconds.is_empty() {
            return Ok(Vec::new());
        }
        let (settling, unanswered) = cycle_settling(execution, in_flight_seconds)?;
        let steps = self.step_pieces(seconds, work)?;
        work.charge(
            seconds
                .len()
                .saturating_mul(steps.len())
                .saturating_mul(8 * f64::MANTISSA_DIGITS as usize),
        )?;
        reserve_solver_items::<(f64, f64, f64)>(work, seconds.len())?;
        Ok(seconds
            .iter()
            .map(|&v| {
                let sides = [-1_i8, 1].map(|side| keep_tail(&steps, side, v - settling));
                (
                    sides[0].0.max(sides[1].0),
                    sides[0].1.min(sides[1].1),
                    unanswered,
                )
            })
            .collect())
    }

    /// The bytes a calendar solve holds: per position asked for (`need`,
    /// both sides) and serving measure, every uncut and window table's
    /// series (four words an entry, allocated once) and, with removal, the
    /// convolutions kept for the later positions' reads (the uncut 12, each
    /// window 5: `queue_continuation`); and the calendar tables of `months`
    /// nodes (`calendar_collocation`): per position every node's and the
    /// limit's eight kinds, as held for the readers, as read by the later
    /// positions (the kinds and, per serving measure of the side, the kinds
    /// through its quantity law) and as each such measure's series.
    fn calendar_solve_bytes(&self, in_flight_seconds: f64, months: usize, need: [i64; 2]) -> usize {
        let measures = self
            .kernel
            .point_prices
            .as_ref()
            .map_or(0, |prices| prices.branch_service.len());
        let windows = if in_flight_seconds > 0.0 {
            1 + ARRIVAL_BOUNDARIES_NS
                .iter()
                .filter(|&&ns| (ns as f64 / 1e9) < in_flight_seconds)
                .count()
        } else {
            0
        };
        let tables = WINDOWS + WINDOW_TABLES * windows;
        let history = 8 + 5 * (windows + 1);
        let positions: usize = need.iter().map(|&deepest| deepest.max(0) as usize).sum();
        let uncut = positions
            .saturating_mul(measures)
            .saturating_mul(4 * tables + history);
        // A side is served by half of the measures (each channel's two
        // touch outcomes, one aggressor a side).
        let serving = measures.div_ceil(2);
        let calendar = positions
            .saturating_mul(months + 2)
            .saturating_mul(CAL_KINDS)
            .saturating_mul(2 + 5 * serving);
        uncut
            .saturating_add(calendar)
            .saturating_mul(std::mem::size_of::<f64>())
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
        &self,
        execution: &ExecutionLaw,
        in_flight_seconds: f64,
        calendar: &[f64],
        lots: i64,
        ahead: i64,
    ) -> Result<f64> {
        let clock = super::fill::CommandClock::of(execution);
        let knots = clock.in_flight_knots()?;
        let search = (usize::BITS - clock.points().leading_zeros()) as usize + 1;
        let windows = if in_flight_seconds > 0.0 {
            2 + ARRIVAL_BOUNDARIES_NS
                .iter()
                .filter(|&&ns| (ns as f64 / 1e9) < in_flight_seconds)
                .count()
        } else {
            1
        };
        let count =
            usize::try_from(lots.max(0)).map_err(|_| "reference cycle quantity overflow")?;
        let cancel_answers = clock.cancel_answers()?.len();
        // The flight carried to its answer and what its reads leave open.
        let mut total = (flight_work(cancel_answers, windows, count)
            + moment_work(cancel_answers, windows, count)
            + knots.len() * search * 3) as f64;
        // The cycle per first row of the review (`reference_cycle`): each
        // lot through the row's joint event-time law over the removal
        // ahead, at the deepest lot and faster side, plus the serving row's
        // reads of its quantity law and the branch itself.
        if let Some(law) = &self.queue_law {
            let removable = (ahead + lots - law.removal.own_lots).max(0);
            let rate = (0..2)
                .map(|side| law.removal.per_lot_rate(side, removable))
                .fold(0.0_f64, f64::max);
            let n = u64::try_from(removable).unwrap_or(0);
            let service = self.kernel.point_prices.as_ref().map_or(1, |prices| {
                prices
                    .branch_service
                    .iter()
                    .map(QueueContinuation::work)
                    .max()
                    .unwrap_or(1)
            });
            for row in law.events.iter().filter(|row| row.probability > 0.0) {
                let removed = -(-rate * row.elapsed_seconds).exp_m1();
                let (weights, _, steps) =
                    binomial_window(n, removed, f64::EPSILON / row.probability.max(f64::EPSILON));
                let reads = if row.trade.is_some() { service } else { 1 };
                total += (count * (weights.len() * reads + steps + 2) + 4 * (count + 1)) as f64;
            }
        }
        let months = calendar.len();
        if months == 0 {
            return Ok(total);
        }
        let posts = clock.post_answers(1.0)?.0.len();
        // The Post's touch law: the first lot's Keep law at every node, read
        // at each Post answer step.
        total += (months * 4 + posts) as f64;
        total += (months * (months + 1) * (count + 2) * 8 + months * (count + 2) * (count + 2) * 16)
            as f64;
        total += moment_work(cancel_answers, windows, count) as f64;
        let flight_work = flight_work(cancel_answers, windows, count) as f64;
        let settled_at = knots.last().copied().unwrap_or(0.0).max(in_flight_seconds);
        let nodes: Vec<f64> = std::iter::once(0.0)
            .chain(calendar.iter().copied())
            .collect();
        let mut unsettled: Vec<u64> = Vec::new();
        let mut settled = 0_usize;
        for g in 1..=months {
            for h in 0..=g {
                let theta = nodes[g] - nodes[h];
                if theta > settled_at {
                    settled += 1
                } else {
                    unsettled.push(theta.to_bits())
                }
            }
        }
        unsettled.sort_unstable();
        unsettled.dedup();
        total += (unsettled.len() + 1) as f64 * flight_work + (settled * (count + 2) * 16) as f64;
        let answers = knots.len();
        // The Keep tables at every node and lot, and the terminal flight's
        // reads between nodes (each the interpolant over a segment's nodes).
        total += ((months + 1) * (count + 1) * (4 * CAL_KINDS + 6)
            + months * ((answers + 1) * (months + 1) + (count + 1) * months * CAL_KINDS))
            as f64;
        total += (ahead.max(0) as f64 + lots as f64) * 2.0;
        Ok(total)
    }

    /// Rows of the review: the work of one Wait law, and of reading the
    /// review once for a quote's cycle.
    pub(crate) fn row_count(&self) -> usize {
        self.rows.len()
    }

    /// The work a queue continuation charges, as an estimate of its own
    /// charges: with `months` = 0 the tables without a calendar of
    /// `queue_service_law` to `position_limits` (`queue_continuation`); with
    /// `months` calendar nodes the calendar's solve of
    /// `queue_continuation_calendar` to the positions a cycle reads
    /// (`position_limits` = its `need`): the uncut and window tables with
    /// their |·|⁺ ones, and the calendar tables (`calendar_collocation`).
    /// Per position its convolutions and the whole and window groups' reads
    /// over their removal mixtures (`binomial_window`, each row at its own
    /// time); for the calendar tables the mixtures at the time quadrature's
    /// points (each read by every node), every node's and check point's
    /// sums over those points, and the nodes' linear system. The positions
    /// in doubling ranges, each at its deepest. None without the joint law.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn queue_continuation_work(
        &self,
        in_flight_seconds: f64,
        months: usize,
        position_limits: [i64; 2],
        removal: &super::model::QueueRemovalLaw,
        own_lots: i64,
        level_lots: [i64; 2],
    ) -> Option<f64> {
        let prices = self.kernel.point_prices.as_ref()?;
        let nodes = if in_flight_seconds > 0.0 {
            1 + ARRIVAL_BOUNDARIES_NS
                .iter()
                .filter(|&&ns| (ns as f64 / 1e9) < in_flight_seconds)
                .count()
        } else {
            0
        };
        let measures: usize = prices.branch_service.iter().map(ServicePmf::work).sum();
        let convolutions = 8 + if months > 0 { 5 } else { 3 } * nodes;
        let m = prices.branch_service.len();
        let per_read = 8 * m + 16;
        let tables = WINDOWS + WINDOW_TABLES * nodes;
        // The time quadrature's points (`calendar_collocation`): 15 per
        // panel, from the expected row time doubling to where the step's
        // survival is below binary64 or the review's horizon.
        let mut points: Vec<f64> = Vec::new();
        if let (true, Some(point)) = (months > 0, self.kernel.point.as_ref()) {
            let total: f64 = self.rows.iter().map(|row| row.point.probability).sum();
            let horizon = self
                .rows
                .iter()
                .map(|row| row.time_support_seconds.upper)
                .fold(0.0, f64::max);
            let scale = self
                .rows
                .iter()
                .map(|row| row.point.probability * row.point.elapsed_seconds)
                .sum::<f64>()
                / total;
            let (mut below, mut edge) = (0.0_f64, scale);
            while scale.is_finite() && scale > 0.0 && below < horizon {
                let upper = edge.min(horizon);
                points.extend(
                    (0..15).map(|index| below + (upper - below) * (f64::from(index) + 0.5) / 15.0),
                );
                if !(point.survival(upper) > f64::EPSILON) {
                    break;
                }
                (below, edge) = (upper, 2.0 * edge);
            }
        }
        let mut total = 0.0;
        for (index, (&limit, side)) in position_limits.iter().zip([-1_i8, 1]).enumerate() {
            let limit = limit.max(1);
            let mut first = 1_i64;
            while first <= limit {
                let deepest = first.saturating_mul(2).saturating_sub(1).min(limit);
                let ahead = (deepest - own_lots).max(0);
                let rate = removal.ahead_rate(side, ahead, level_lots[index]);
                let width = |seconds: f64| {
                    binomial_window(
                        ahead.unsigned_abs(),
                        -(-rate * seconds).exp_m1(),
                        f64::EPSILON,
                    )
                    .0
                    .len()
                };
                let rows: usize = self
                    .rows
                    .iter()
                    .map(|row| width(row.point.elapsed_seconds))
                    .sum();
                let calendar = if months == 0 {
                    0
                } else {
                    let mixed: usize = points.iter().map(|&seconds| width(seconds)).sum();
                    mixed
                        .saturating_mul(months + 2)
                        .saturating_add(
                            points
                                .len()
                                .saturating_mul(2 * months)
                                .saturating_mul(2 * months + 2),
                        )
                        .saturating_add(months * months * months / 3)
                };
                let per_position = measures
                    .saturating_mul(convolutions)
                    .saturating_add(tables)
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
        self.kernel
            .point_prices
            .as_ref()
            .map(|prices| prices.branch_service.to_vec())
            .ok_or_else(|| {
                "Unknown: no joint law of the service quantity and its marks at this cut".into()
            })
    }
}

/// Split a dominant segment in the grid's logarithmic time coordinate.
/// Broad errors still use the ordinary order refinement.
fn split_calendar_defect(breaks: &mut Vec<f64>, defects: &[f64], scale: f64) -> bool {
    if defects.len() < 2 {
        return false;
    }
    let (mut worst, mut peak, mut next) = (0, 0.0_f64, 0.0_f64);
    for (index, &defect) in defects.iter().enumerate() {
        if defect > peak {
            (worst, peak, next) = (index, defect, peak);
        } else {
            next = next.max(defect);
        }
    }
    if peak <= 2.0 * next {
        return false;
    }
    let (left, right) = (breaks[worst], breaks[worst + 1]);
    let middle = left + scale * (0.5 * ((right - left) / scale).ln_1p()).exp_m1();
    if !(left < middle && middle < right) {
        return false;
    }
    breaks.insert(worst + 1, middle);
    true
}

/// Index of each table of a `QueueContinuation` (`queue_continuation`):
/// W, C, F, D, R, C_R, then (K, K^C, |K^C|⁺) of each in-flight window.
pub(super) const FILL: usize = 0;
pub(super) const MARK: usize = 1;
pub(super) const FILL_SECONDS: usize = 2;
pub(super) const REST_SECONDS: usize = 3;
pub(super) const RECEDE: usize = 4;
pub(super) const RECEDE_MARK: usize = 5;
/// S_R: E[time of the end; the policy ends on a receding change with the
/// lot unfilled] (`queue_continuation`).
pub(super) const RECEDE_SECONDS: usize = 6;
pub(super) const WINDOWS: usize = 7;
/// Tables of each in-flight window: K, K^C, and |K^C|⁺ (K^C with every
/// price change along the path taken absolute: `queue_continuation`).
pub(super) const WINDOW_TABLES: usize = 3;
/// The kinds of a calendar table (`calendar_collocation`): the lot's Keep
/// law truncated at a time v, A, D, E^I, E^R, the signed price changes C
/// and C^R, and |C|⁺, |C^R|⁺ (the same expectations with every price
/// change along the path absolute).
const CAL_FILL: usize = 0;
const CAL_REST: usize = 1;
const CAL_IMPROVE: usize = 2;
const CAL_RECEDE: usize = 3;
const CAL_MARK: usize = 4;
const CAL_RECEDE_MARK: usize = 5;
const CAL_ABS_MARK: usize = 6;
const CAL_ABS_RECEDE_MARK: usize = 7;
const CAL_KINDS: usize = 8;
/// Entries of the whole law by row (`CalendarTables::whole_by_row`): W, C,
/// F, D, R, C_R, S_R.
const BY_ROW: usize = 7;

/// The rows of `queue_continuation` at one time t (each row at its own
/// conditional mean time): their masses by row class, and for an in-flight
/// window the windows its remaining time falls between (`window_split`).
struct RowGroup {
    time: f64,
    /// Index of `time` in the side's sorted piece (or row) times.
    time_index: usize,
    split: [(usize, f64); 2],
    mass: f64,
    improve: f64,
    recede: f64,
    recede_mark: f64,
    /// (mass, mass × change, mass × |change|) of the rows that leave the lot
    /// where it is, the serving trades of no ordinary quantity included.
    leave: (f64, f64, f64),
    /// Per serving measure, (mass, mass × carried, mass × |carried|) of the
    /// trades that keep the touch, and of the trades that move it (they end
    /// the order).
    serve: Vec<[f64; 3]>,
    ending: Vec<[f64; 3]>,
}

/// One row of the step's time law at one time (`StepTimeLaw`): the row
/// (index into `QueueServiceLaw::events`), its normalized density there
/// (per second; for an atom its mass), the time, and the row's price change
/// and carried part at that time.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct CalendarPiece {
    pub row: usize,
    pub mass: f64,
    pub seconds: f64,
    pub change_ticks: f64,
    pub carried_ticks: f64,
}

/// The calendar of a queue service law: the time nodes of its calendar
/// tables (`CalendarGrid`, `calendar_collocation`) and the tables solved on
/// them. Derived from the review's hazards where the reference builds the
/// law, and used only by the reference's own cycles
/// (`ReferenceCycle::truncated`): it is not serialized, so a law read back
/// from the WAL or a checkpoint has none. The background solve for the
/// decision worker's continuation does not build calendar tables. It
/// takes no part in equality.
#[derive(Clone, Default)]
pub struct QueueCalendar(Option<std::sync::Arc<CalendarLaw>>);

/// Inputs to both the queue tables and `step_pieces`. The unnormalized
/// public rows and unsplit hazards are needed for the latter even when the
/// published time law agrees. Keep only immutable inputs, without the
/// plain law's continuation or the mutable quadrature cache.
struct CalendarInputs {
    market_version: String,
    response_version: String,
    touch_ticks: [i64; 2],
    rows: std::sync::Arc<[StepRow]>,
    hazards: Option<std::sync::Arc<PointHazards>>,
    prices: Option<std::sync::Arc<PointPrices>>,
    in_flight_seconds: f64,
    removal: QueueContinuationRemoval,
    settling: (f64, f64),
}

impl CalendarInputs {
    fn matches(&self, review: &InventoryReview, law: &QueueServiceLaw, settling: (f64, f64)) -> bool {
        self.market_version == law.market_parameters_sha256
            && self.response_version == law.time.price_response_version_sha256
            && self.touch_ticks == [review.touch.bid_ticks, review.touch.ask_ticks]
            && self.in_flight_seconds.to_bits() == law.in_flight_seconds.to_bits()
            // Calendar solves use the request's depth on each side.
            && QueueContinuationRemoval {
                position_limits: law.removal.position_limits,
                ..self.removal
            } == law.removal
            && self.settling == settling
            && self.rows == review.rows
            && self.hazards == review.kernel.point
            && self.prices == review.kernel.point_prices
    }
}

pub(super) struct CalendarLaw {
    inputs: std::sync::Arc<CalendarInputs>,
    /// The request (`CalendarRequest`): its horizon, positions and targets.
    horizon: f64,
    need: [i64; 2],
    stop_target: f64,
    refine: Option<f64>,
    reads: [Vec<(i64, i64)>; 2],
    /// Mandatory atom and horizon boundaries before local refinement.
    base_breaks: std::sync::Arc<[f64]>,
    /// The time nodes chosen (`InventoryReview::queue_service_law`), and
    /// their times.
    grid: CalendarGrid,
    seconds: Vec<f64>,
    /// Per node and side (ask, bid), `keep_tail_bound` at the node: the
    /// Keep phase of any lot not ended by it (`CalendarTables::enclosed`).
    keep_tails: Vec<[f64; 2]>,
    /// Per node, the bound on a cycle still running at it
    /// (`QueueCalendar::running`).
    running: Vec<f64>,
    /// The largest error bound of a cycle's law at any time from its table
    /// reads: Σ over the positions it reads of its lots' bounds (filled,
    /// ended by an improving or a receding own-side change;
    /// `QueueCalendar::reached`), and the largest parts of a lot's bound:
    /// the defect between the nodes, and the time quadrature's (its rules'
    /// difference and what it leaves out).
    reached: std::sync::OnceLock<(f64, f64, f64)>,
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
    /// The horizon, seconds after a Post: the last node at most.
    pub horizon: f64,
    /// The deepest queue position a reference cycle reads, per ask (0) and
    /// bid (1): the lots ahead at its Post plus its lots.
    pub need: [i64; 2],
    /// The running mass the last node may leave: the tables end at the
    /// first time whose `model_cycle_running_bound` is within it. Without
    /// `refine` it is also the tables' error target.
    pub stop_target: f64,
    /// The error a cycle's law may carry at any time from its table reads:
    /// the sum, over the positions the cycle reads, of the error
    /// estimates of its lots' laws (filled, ended by an improving or a
    /// receding own-side change). The collocation's order is doubled, or
    /// its time quadrature's panels halved, until that sum is within it for
    /// every cycle or the next solve does not fit. None: `stop_target`.
    pub refine: Option<f64>,
    /// The calendar of the reference this one renews, if any: its order,
    /// panels and compatible local splits seed the new grid.
    pub previous: Option<&'a QueueCalendar>,
    /// Per ask (0) and bid (1), the queue positions each reference cycle
    /// reads, (first, last): the lots ahead at its Post plus one, to that
    /// plus its lots less one. The error reached is summed over each (empty:
    /// the largest of a single position to `need`); every position to
    /// `need` is solved.
    pub reads: [&'a [(i64, i64)]; 2],
}

impl QueueCalendar {
    /// Whether this calendar was built for `request` (none for none).
    fn answers(&self, request: Option<&CalendarRequest<'_>>) -> bool {
        match (self.0.as_ref(), request) {
            (None, None) => true,
            (Some(law), Some(request)) => {
                law.horizon == request.horizon
                    && law.need == request.need
                    && law.stop_target == request.stop_target
                    && law.refine == request.refine
                    && law.reads[0] == request.reads[0]
                    && law.reads[1] == request.reads[1]
            }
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

    /// The precision reached: the largest error estimate of a cycle's law
    /// at any time from its table reads, the sum over the positions it
    /// reads of its lots' estimates (`CalendarRequest::refine`,
    /// `CalendarTables::error`: empirical, not a certificate). None where
    /// no calendar solve finished.
    pub fn reached(&self) -> Option<f64> {
        self.0.as_ref()?.reached.get().map(|reached| reached.0)
    }

    /// The request's stop and error targets (`CalendarRequest`); None
    /// without a calendar.
    pub fn targets(&self) -> Option<(f64, Option<f64>)> {
        self.0.as_ref().map(|law| (law.stop_target, law.refine))
    }

    /// The calendar nodes, seconds after a quote's Post; empty without.
    pub fn seconds(&self) -> &[f64] {
        self.0.as_ref().map_or(&[], |law| law.seconds.as_slice())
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
    keep_tail(steps, side, seconds).0
}

/// `keep_tail_bound` with the θ it was taken at (zero where the bound is
/// one). At a fixed θ the same inequality holds at every time, so for
/// s ≥ `seconds` the true tail is at most bound · e^{−θ(s − seconds)}, and
/// ∫ over s ≥ `seconds` of it at most bound/θ.
fn keep_tail(steps: &[StepPiece], side: i8, seconds: f64) -> (f64, f64) {
    if !(seconds > 0.0) {
        return (1.0, 0.0);
    }
    let index = usize::from(side > 0);
    if !steps.iter().any(|step| step.ends[index] && step.mass > 0.0) {
        return (1.0, 0.0);
    }
    let moment = |theta: f64, ends: bool| -> f64 {
        steps
            .iter()
            .filter(|step| step.ends[index] == ends)
            .map(|step| step.mass * (theta * step.upper).exp())
            .sum()
    };
    let exponent = |theta: f64| -> f64 {
        let going = moment(theta, false);
        if !(going < 1.0) {
            return f64::INFINITY;
        }
        -theta * seconds + moment(theta, true).ln() - (-going).ln_1p()
    };
    // An upper end of the θ with M_N(θ) < 1.
    let longest = steps
        .iter()
        .map(|step| step.upper)
        .fold(0.0, f64::max)
        .max(f64::MIN_POSITIVE);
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
        if exponent(left) <= exponent(right) {
            high = right
        } else {
            low = left
        }
    }
    let (at_low, at_high) = (exponent(low), exponent(high));
    let (least, theta) = if at_low <= at_high {
        (at_low, low)
    } else {
        (at_high, high)
    };
    if least < 0.0 {
        (least.exp(), theta)
    } else {
        (1.0, 0.0)
    }
}

/// The flights' settling time (every Cancel answer step and in-flight
/// window past) and the Cancels never answered, whose order rests on
/// (`truncated_cycle`). Without the Cancel answer law no cycle has an end:
/// every one may still run.
fn cycle_settling(execution: &ExecutionLaw, in_flight_seconds: f64) -> Result<(f64, f64)> {
    let clock = super::fill::CommandClock::of(execution);
    Ok(match clock.in_flight_knots() {
        Ok(knots) => match knots.last() {
            Some(&last) => (
                last.max(in_flight_seconds),
                clock
                    .standing(super::fill::Life::Cancelling, 0.0, last)?
                    .live,
            ),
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
fn running_bounds(
    steps: &[StepPiece],
    seconds: &[f64],
    settling: f64,
    unanswered: f64,
) -> Vec<f64> {
    let mut least = 1.0_f64;
    seconds
        .iter()
        .map(|&v| {
            let bound = ([-1_i8, 1]
                .iter()
                .map(|&side| keep_tail_bound(steps, side, v - settling))
                .fold(0.0, f64::max)
                + unanswered)
                .clamp(0.0, 1.0);
            least = least.min(bound);
            least
        })
        .collect()
}

fn window_split(calendar: &[f64], g: usize, remaining: f64) -> [(usize, f64); 2] {
    let at = calendar[..=g]
        .partition_point(|&node| node <= remaining)
        .saturating_sub(1);
    if at >= g {
        [(g, 1.0), (g, 0.0)]
    } else {
        let upper =
            ((remaining - calendar[at]) / (calendar[at + 1] - calendar[at])).clamp(0.0, 1.0);
        [(at, 1.0 - upper), (at + 1, upper)]
    }
}

/// The time law of one review step as the calendar collocation reads it:
/// the review's own first-arrival densities, not its rows' buckets
/// (`QueueTimeLaw::with`).
pub(super) struct StepTimeLaw<'a> {
    /// Frozen production coefficients for interval integration. A point
    /// callback alone cannot certify the measure between its samples.
    source: Option<&'a QueueTimeLaw>,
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
    /// The lot of an order whose command is in flight (the in-flight
    /// windows): it stays exposed whatever its touch does. A receding
    /// own-side change leaves it where it is, with its price change; every
    /// same-price trade serves it, also one that moves the touch; an
    /// improving change puts it behind the touch and ends the exposure.
    in_flight: bool,
    rows: &'a [QueueEventRow],
    pmfs: &'a [ServicePmf],
    impacts: &'a [ServicePmf],
    abs_impacts: &'a [ServicePmf],
    /// The measures that serve the side, increasing.
    serving: Vec<usize>,
}

impl<'a> SideClasses<'a> {
    const LEAVE: usize = 0;

    fn new(
        side: i8,
        in_flight: bool,
        rows: &'a [QueueEventRow],
        pmfs: &'a [ServicePmf],
        impacts: &'a [ServicePmf],
        abs_impacts: &'a [ServicePmf],
    ) -> Result<Self> {
        let mut serving: Vec<usize> = rows
            .iter()
            .filter_map(|row| {
                row.trade
                    .filter(|&(aggressor, _)| aggressor == -side)
                    .map(|(_, measure)| measure)
            })
            .collect();
        serving.sort_unstable();
        serving.dedup();
        if serving.iter().any(|&measure| measure >= pmfs.len())
            || impacts.len() != pmfs.len()
            || abs_impacts.len() != pmfs.len()
        {
            return Err("queue service measure outside the market law".into());
        }
        Ok(Self {
            side,
            in_flight,
            rows,
            pmfs,
            impacts,
            abs_impacts,
            serving,
        })
    }

    fn serve(&self, at: usize) -> usize {
        3 + 3 * at
    }
    fn ending(&self, at: usize) -> usize {
        3 + 3 * self.serving.len() + 3 * at
    }
    fn improve(&self) -> usize {
        3 + 6 * self.serving.len()
    }
    fn recede(&self) -> usize {
        4 + 6 * self.serving.len()
    }
    fn mass(&self) -> usize {
        7 + 6 * self.serving.len()
    }
    fn moment(&self) -> usize {
        8 + 6 * self.serving.len()
    }
    /// Entries of a class vector, and of its part the tables are read
    /// through (`LEAVE` and every `serve`).
    fn width(&self) -> usize {
        9 + 6 * self.serving.len()
    }
    fn reads(&self) -> usize {
        3 + 3 * self.serving.len()
    }

    fn own_shift(&self, row: &QueueEventRow) -> Option<bool> {
        match row.shift {
            Some((side, improved)) if side == self.side && row.trade.is_none() => Some(improved),
            _ => None,
        }
    }

    /// `weight` times the mass of `piece` at its time, into its row's class.
    fn add(&self, out: &mut [f64], piece: &CalendarPiece, weight: f64) -> Result<()> {
        let row = self
            .rows
            .get(piece.row)
            .ok_or("queue calendar piece outside the law's rows")?;
        let weight = weight * piece.mass;
        let (change, carried) = (piece.change_ticks, piece.carried_ticks);
        out[self.mass()] += weight;
        out[self.moment()] += weight * piece.seconds;
        let triple = |out: &mut [f64], at: usize, mark: f64, abs: f64| {
            out[at] += weight;
            out[at + 1] += weight * mark;
            out[at + 2] += weight * abs;
        };
        let shifted = self.own_shift(row);
        let serves = match row.trade {
            Some((aggressor, measure)) if aggressor == -self.side => {
                Some((measure, row.touch_changed && !self.in_flight))
            }
            _ => None,
        };
        match (shifted, serves) {
            (Some(false), _) if !self.in_flight => triple(out, self.recede(), change, change.abs()),
            (Some(true), _) => out[self.improve()] += weight,
            (_, Some((measure, ends))) => {
                let at = self
                    .serving
                    .iter()
                    .position(|&entry| entry == measure)
                    .ok_or("queue continuation lost its serving measure")?;
                triple(
                    out,
                    if ends {
                        self.ending(at)
                    } else {
                        self.serve(at)
                    },
                    carried,
                    carried.abs(),
                );
                if !ends {
                    // S = 0 leaves the lot where it is, with its marks.
                    let zero = self.pmfs[measure].zero();
                    out[Self::LEAVE] += weight * zero;
                    out[Self::LEAVE + 1] +=
                        weight * (self.impacts[measure].zero() + carried * zero);
                    out[Self::LEAVE + 2] +=
                        weight * (self.abs_impacts[measure].zero() + carried.abs() * zero);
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
            let (serve, end) = (
                &c[self.serve(at)..self.serve(at) + 3],
                &c[self.ending(at)..self.ending(at) + 3],
            );
            let both = [serve[0] + end[0], serve[1] + end[1], serve[2] + end[2]];
            out[CAL_FILL] += both[0] * tail;
            out[CAL_MARK] += both[0] * tail_mark + both[1] * tail;
            out[CAL_ABS_MARK] += both[0] * tail_abs + both[2] * tail;
            out[CAL_RECEDE] += end[0] * (1.0 - tail);
            out[CAL_RECEDE_MARK] +=
                end[0] * (self.impacts[measure].tail(0) - tail_mark) + end[1] * (1.0 - tail);
            out[CAL_ABS_RECEDE_MARK] +=
                end[0] * (self.abs_impacts[measure].tail(0) - tail_abs) + end[2] * (1.0 - tail);
        }
    }
}

/// Chebyshev–Lobatto points of degree n on [0, 1]: sin²(πj/2n), j = 0..=n.
fn lobatto_points(n: usize) -> Vec<f64> {
    (0..=n)
        .map(|j| {
            (std::f64::consts::FRAC_PI_2 * j as f64 / n as f64)
                .sin()
                .powi(2)
        })
        .collect()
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
    let mut weights: Vec<f64> = (0..points.len())
        .map(|j| {
            let log: f64 = points
                .iter()
                .enumerate()
                .filter(|&(k, _)| k != j)
                .map(|(_, &point)| (points[j] - point).abs().ln())
                .sum();
            let negative = points
                .iter()
                .enumerate()
                .filter(|&(k, &point)| k != j && points[j] < point)
                .count();
            (if negative % 2 == 1 { -1.0 } else { 1.0 }, -log)
        })
        .map(|(sign, log): (f64, f64)| sign * log.exp())
        .collect();
    // exp of the logs can overflow only for degenerate points; rescale by the largest finite weight.
    let largest = weights
        .iter()
        .map(|weight| weight.abs())
        .fold(0.0, f64::max);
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
    super::performance::note(super::performance::Operation::MatrixFactor);
    pivots.clear();
    for k in 0..n {
        let pivot = (k..n)
            .max_by(|&i, &j| a[i * n + k].abs().total_cmp(&a[j * n + k].abs()))
            .unwrap_or(k);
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
    super::performance::note(super::performance::Operation::MatrixSolve);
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
        if !(scale.is_finite() && scale > 0.0)
            || order < 2
            || breaks.len() < 2
            || breaks[0] != 0.0
            || breaks.iter().any(|point| !point.is_finite())
            || breaks.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err("invalid calendar collocation grid".into());
        }
        let weights = (0..=order)
            .map(|j| {
                (if j % 2 == 0 { 1.0 } else { -1.0 }) * if j == 0 || j == order { 0.5 } else { 1.0 }
            })
            .collect();
        Ok(Self {
            scale,
            breaks,
            order,
            halvings,
            lobatto: lobatto_points(order),
            weights,
        })
    }

    /// The grid without a node: `calendar_collocation` on it solves the
    /// limit v = ∞ alone, the whole Keep law under the step's time law
    /// (`CalendarTables::whole`, `whole_by_row`).
    pub(super) fn limit_only(scale: f64) -> Result<Self> {
        if !(scale.is_finite() && scale > 0.0) {
            return Err("invalid calendar collocation grid".into());
        }
        Ok(Self {
            scale,
            breaks: vec![0.0],
            order: 2,
            halvings: 0,
            lobatto: lobatto_points(2),
            weights: vec![0.5, -1.0, 0.5],
        })
    }

    fn segments(&self) -> usize {
        self.breaks.len() - 1
    }

    /// Unknown nodes: `order` per segment.
    pub(super) fn nodes(&self) -> usize {
        self.segments() * self.order
    }

    fn span(&self, segment: usize) -> f64 {
        ((self.breaks[segment + 1] - self.breaks[segment]) / self.scale).ln_1p()
    }

    /// The time of unit point `z` of `segment`.
    fn time(&self, segment: usize, z: f64) -> f64 {
        if z >= 1.0 {
            self.breaks[segment + 1]
        } else {
            self.breaks[segment] + self.scale * (self.span(segment) * z).exp_m1()
        }
    }

    /// The node times, increasing: node g (from 1) is point g − i·order of
    /// segment i = ⌈g/order⌉ − 1.
    pub(super) fn seconds(&self) -> Vec<f64> {
        (0..self.segments())
            .flat_map(|segment| (1..=self.order).map(move |j| (segment, j)))
            .map(|(segment, j)| self.time(segment, self.lobatto[j]))
            .collect()
    }

    /// The check times: the points of twice the degree between the nodes.
    fn checks(&self) -> Vec<f64> {
        let finer = lobatto_points(2 * self.order);
        (0..self.segments())
            .flat_map(|segment| (0..self.order).map(move |c| (segment, c)))
            .map(|(segment, c)| self.time(segment, finer[2 * c + 1]))
            .collect()
    }

    /// The verification times: the points of four times the degree between
    /// the nodes and the check points, two per check point.
    fn verifications(&self) -> Vec<f64> {
        let finest = lobatto_points(4 * self.order);
        (0..self.segments())
            .flat_map(|segment| (0..2 * self.order).map(move |c| (segment, c)))
            .map(|(segment, c)| self.time(segment, finest[2 * c + 1]))
            .collect()
    }

    /// The segment that holds the time `u` ∈ [0, V].
    fn segment_of(&self, u: f64) -> usize {
        (self
            .breaks
            .partition_point(|&point| point <= u)
            .saturating_sub(1))
        .min(self.segments() - 1)
    }

    /// ℓ_j of `segment` at the time `u` within it, j = 0..=order: the
    /// table at u is Σ_j out[j]·(the node `segment`·order + j, node 0 zero).
    fn basis(&self, segment: usize, u: f64, out: &mut [f64]) {
        let z = (((u - self.breaks[segment]) / self.scale).ln_1p() / self.span(segment))
            .clamp(0.0, 1.0);
        lagrange_basis(
            &self.lobatto,
            &self.weights,
            if u >= self.breaks[segment + 1] {
                1.0
            } else {
                z
            },
            out,
        );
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

/// Enclose the exact Lobatto transform with the endpoint halving already
/// included. Reduce the rational angle before evaluating the cosine.
fn calendar_chebyshev_transform(degree: usize, work: &mut dyn SolverWork) -> Result<Vec<Interval>> {
    let width = degree + 1;
    reserve_solver_items::<Interval>(work, width * width + width)?;
    work.charge(width.saturating_mul(64 + width))?;
    let n = Interval::from_integer(degree as i128);
    let pi = Interval::new(std::f64::consts::PI, std::f64::consts::PI.next_up())?;
    let mut cosines = Vec::with_capacity(width);
    for j in 0..=degree {
        let folded = j.min(degree - j);
        let x = pi.mul(Interval::from_integer(folded as i128))?.div_positive(n)?;
        let x2 = x.square()?;
        let mut term = Interval::point(1.0);
        let mut sum = term;
        for k in 1..=12 {
            term = term.mul(x2)?.div_positive(Interval::point((2 * k * (2 * k - 1)) as f64))?;
            sum = if k % 2 == 0 { sum.add(term)? } else { sum.sub(term)? };
        }
        // For 0 <= x <= pi/2, the next term bounds the alternating tail.
        let next = term.mul(x2)?.div_positive(Interval::point(26.0 * 25.0))?;
        sum = sum.add(Interval::new(-next.upper, 0.0)?)?;
        cosines.push(if j > folded { sum.scale(-1.0)? } else { sum });
    }
    let mut transform = Vec::with_capacity(width * width);
    for k in 0..=degree {
        for j in 0..=degree {
            let phase = (k * j) % (2 * degree);
            let reduced = phase.min(2 * degree - phase);
            let scale = (if k == 0 || k == degree { 0.5 } else { 1.0 })
                * (if j == 0 || j == degree { 0.5 } else { 1.0 });
            transform.push(cosines[reduced].scale(2.0 * scale)?.div_positive(n)?);
        }
    }
    Ok(transform)
}

/// Evaluate each degree-n cardinal polynomial at the odd degree-2n
/// Lobatto points. Both transforms use the same cos(k theta) convention,
/// where theta increases as the calendar coordinate increases.
fn calendar_check_basis(
    order: usize,
    fine_transform: &[Interval],
    work: &mut dyn SolverWork,
) -> Result<Vec<Interval>> {
    let width = order + 1;
    let fine_width = 2 * order + 1;
    let coarse_transform = calendar_chebyshev_transform(order, work)?;
    reserve_solver_items::<Interval>(work, order * width)?;
    work.charge(order.saturating_mul(width).saturating_mul(width))?;
    let mut basis = Vec::with_capacity(order * width);
    for c in 0..order {
        let check = 2 * c + 1;
        for j in 0..width {
            let mut weight = Interval::point(0.0);
            for k in 0..width {
                let cosine = if k == 0 {
                    Interval::point(1.0)
                } else {
                    // At an interior row and column, the fine transform
                    // stores cos(k theta) divided by order.
                    fine_transform[k * fine_width + check].scale(order as f64)?
                };
                weight = weight.add(coarse_transform[k * width + j].mul(cosine)?)?;
            }
            basis.push(weight);
        }
    }
    Ok(basis)
}

/// Enclose the physical times of the interleaved solve and check points.
/// Segment endpoints are stored times, and so need no logarithmic mapping.
fn calendar_node_time_bounds(
    grid: &CalendarGrid,
    transform: &[Interval],
    work: &mut dyn SolverWork,
) -> Result<Vec<Interval>> {
    let degree = 2 * grid.order;
    let width = degree + 1;
    reserve_solver_items::<Interval>(work, grid.segments() * degree)?;
    work.charge(grid.segments().saturating_mul(width).saturating_mul(256))?;
    let zero = Interval::point(0.0);
    let one = Interval::point(1.0);
    let scale = Interval::point(grid.scale);
    let mut times = Vec::with_capacity(grid.segments() * degree);
    for pair in grid.breaks.windows(2) {
        let origin = Interval::point(pair[0]);
        let end = Interval::point(pair[1]);
        let span = end.sub(origin)?.div_positive(scale)?.add(one)?.ln()?.max(zero);
        for &weight in &transform[width + 1..width + degree] {
            // Row one and interior columns have coefficient cos(theta)/n.
            let cosine = weight.mul(Interval::from_integer(grid.order as i128))?;
            let z = one.sub(cosine)?.scale(0.5)?.probability()?;
            let offset = span.mul(z)?.exp()?.sub(one)?.max(zero).mul(scale)?;
            times.push(origin.add(offset)?.max(origin).min(end));
        }
        times.push(end);
    }
    Ok(times)
}

/// Exact coarse Lobatto nodes in the unit log-time coordinate.
fn calendar_unit_nodes(order: usize, transform: &[Interval]) -> Result<Vec<Interval>> {
    let width = 2 * order + 1;
    let mut nodes = Vec::with_capacity(order + 1);
    nodes.push(Interval::point(0.0));
    for j in 1..order {
        let cosine = transform[width + 2 * j].mul(Interval::from_integer(order as i128))?;
        nodes.push(Interval::point(1.0).sub(cosine)?.scale(0.5)?.probability()?);
    }
    nodes.push(Interval::point(1.0));
    Ok(nodes)
}

/// Absolute coefficient sum for the removal-dependent reads at each stored
/// Kronrod point. A split panel can read a point outside the target's time
/// support using a signed coefficient, so its full-panel mass is insufficient.
fn calendar_mixture_coefficients(
    targets: &[CalendarTarget],
    point_classes: &[f64],
    classes: &SideClasses<'_>,
    work: &mut dyn SolverWork,
) -> Result<Vec<f64>> {
    let width = classes.width();
    let reads = classes.reads();
    let serving = reads - SideClasses::LEAVE - 3;
    let trade_end = reads + serving;
    let absolute_sum = |weights: &[f64]| {
        Interval::sum(weights.iter().map(|weight| Interval::point(weight.abs())))
    };
    let points = point_classes.len() / width;
    reserve_solver_items::<f64>(work, points)?;
    reserve_solver_items::<Interval>(work, 3 * points)?;
    work.charge(point_classes.len())?;
    let mut product_coefficients = Vec::with_capacity(points);
    for weights in point_classes.chunks_exact(width) {
        product_coefficients.push((
            absolute_sum(&weights[..reads])?,
            absolute_sum(&weights[3..trade_end])?,
        ));
    }
    let mut point_sums = vec![Interval::point(0.0); points];
    let mut maximum = vec![0.0_f64; points];
    for target in targets {
        let product_entries = target.products.iter().map(|entry| entry.2.len()).sum::<usize>();
        let explicit_entries = target.explicit[0].iter().map(|entry| entry.2.len()).sum::<usize>();
        work.charge(
            points
                .saturating_add(product_entries)
                .saturating_add(explicit_entries)
                .saturating_add(target.direct[0].len().saturating_mul(width)),
        )?;
        point_sums.fill(Interval::point(0.0));
        for (point, segment, basis) in &target.products {
            let (continuation, direct) = product_coefficients[*point];
            let skip_zero_node = usize::from(*segment == 0);
            let coefficient = continuation
                .mul(absolute_sum(&basis[skip_zero_node..])?)?
                .add(direct)?;
            point_sums[*point] = point_sums[*point].add(coefficient)?;
        }
        for (point, segment, weights) in &target.explicit[0] {
            let skip_zero_node = usize::from(*segment == 0) * reads;
            point_sums[*point] = point_sums[*point].add(absolute_sum(&weights[skip_zero_node..])?)?;
        }
        for (point, weights) in &target.direct[0] {
            point_sums[*point] = point_sums[*point].add(absolute_sum(&weights[3..trade_end])?)?;
        }
        for (maximum, sum) in maximum.iter_mut().zip(&point_sums) {
            *maximum = maximum.max(sum.upper);
        }
    }
    Ok(maximum)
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
    /// (x − 1)·16 + kind, then + 8 + kind of the limit: the error
    /// estimate (`error`), and its proved part alone (`proved`).
    errors: Vec<f64>,
    proved_errors: Vec<f64>,
    /// The largest parts of the errors over the positions: the defect
    /// between the nodes, the time quadratures' embedded differences, and
    /// what the quadratures and the removal mixtures leave out.
    pub defect: f64,
    /// Local probability defects used only to choose the next grid.
    segment_defects: Vec<f64>,
    pub quadrature: f64,
    pub left_out: f64,
    /// How many (position, kind) have no bound: between their nodes (the
    /// coefficients of the right side do not decay, or the remainder taken
    /// from them does not cover the interpolant of four times the degree),
    /// or because A + E^I + E^R leaves [0, 1] at a node by more than their
    /// bounds. Their error is the table's whole size.
    pub unresolved: usize,
    /// The tables of a lot in flight (`SideClasses::in_flight`), solved to
    /// the grid's end alone: they hold no limit, no F and no part by row.
    in_flight: bool,
    /// In flight: the tables ended where A and |C|⁺ fell below binary64 at
    /// every node, and are zero at every later position.
    pub settled: bool,
    /// Per node, `keep_tail_bound` of the side at it (`enclosed`); empty
    /// until the law's calendar sets it.
    keep_tails: Vec<f64>,
    /// First-event bounds at the calendar nodes, including time atoms.
    first_event: Vec<FirstEventBound>,
    /// Per position, F of the whole law, E[time of the fill; filled], and
    /// the most it errs by.
    fill_seconds: Vec<[f64; 2]>,
    /// The same for S_R, E[time of the end; a receding end].
    recede_seconds: Vec<[f64; 2]>,
    /// Per position and row of the law, the row's part of the whole law
    /// (`whole_by_row`), and the rows of the law.
    by_row: Vec<f64>,
    rows: usize,
}

#[derive(Debug)]
struct FirstEventBound {
    cdf_upper: f64,
    improve_lower: f64,
    recede_lower: f64,
    truncated_seconds_lower: f64,
    truncated_seconds_upper: f64,
}

impl CalendarTables {
    /// The bytes the tables hold for their readers.
    pub(super) fn bytes(&self) -> usize {
        (self.values.len()
            + self.errors.len()
            + self.proved_errors.len()
            + self.by_row.len()
            + 2 * (self.fill_seconds.len() + self.recede_seconds.len())
            + self.keep_tails.len()
            + self.segment_defects.len()
            + self.seconds.len())
            * std::mem::size_of::<f64>()
            + self.first_event.len() * std::mem::size_of::<FirstEventBound>()
    }

    fn require(&self, x: i64) -> Result<usize> {
        usize::try_from(x).ok().filter(|&x| x >= 1 && x <= self.positions)
            .ok_or_else(|| "Unknown: queue position past the solved calendar tables (their position limit or budget)".into())
    }

    /// Bound E[min(v, stop)] at a calendar node for any working lot.
    fn holding_at_node(&self, node: usize) -> Result<Interval> {
        if node == 0 {
            return Ok(Interval::point(0.0));
        }
        let v = self.seconds[node - 1];
        match self.first_event.get(node - 1) {
            Some(first) => Interval::new(first.truncated_seconds_lower, first.truncated_seconds_upper),
            None => Interval::new(0.0, v),
        }
    }

    /// The truncated holding moment is nondecreasing and 1-Lipschitz in
    /// time. Extend the node bounds to both ends of the queried interval.
    fn holding_at_time(&self, time: Interval) -> Result<Interval> {
        let left = self.seconds.partition_point(|&node| node <= time.lower);
        let left_time = left.checked_sub(1).map_or(0.0, |index| self.seconds[index]);
        let anchor = self.holding_at_node(left)?;
        let elapsed = Interval::point(time.upper).sub(Interval::point(left_time))?;
        let mut lower = anchor.lower;
        let mut upper = time.upper.min(anchor.add(elapsed)?.upper);
        let right = self.seconds.partition_point(|&node| node < time.upper);
        if let Some(&node) = self.seconds.get(right) {
            let next = self.holding_at_node(right + 1)?;
            upper = upper.min(next.upper);
            let earlier = Interval::point(node).sub(Interval::point(time.lower))?;
            lower = lower.max(next.sub(earlier)?.lower);
        }
        Interval::new(lower, upper)
    }

    /// The kinds of the lot at position x ≥ 1 truncated at node g ≥ 1;
    /// node 0 (the start) and position 0 (a lot already filled) are zero.
    pub(super) fn node(&self, node: usize, x: i64) -> Result<[f64; CAL_KINDS]> {
        let mut kinds = [0.0; CAL_KINDS];
        if node == 0 || x <= 0 {
            return Ok(kinds);
        }
        let at =
            (self.require(x)? - 1) * (self.seconds.len() + 1) * CAL_KINDS + (node - 1) * CAL_KINDS;
        kinds.copy_from_slice(&self.values[at..at + CAL_KINDS]);
        Ok(kinds)
    }

    /// The kinds of the whole Keep law (v = ∞) at position x ≥ 1.
    pub(super) fn limit(&self, x: i64) -> Result<[f64; CAL_KINDS]> {
        if self.in_flight {
            return Err("the in-flight tables hold no limit".into());
        }
        if x <= 0 {
            return Ok([0.0; CAL_KINDS]);
        }
        self.node(self.seconds.len() + 1, x)
    }

    /// The whole Keep law of the lot at x ≥ 1 as the uncut tables hold a
    /// lot (`QueueContinuation::lot`): W, C, F, D, R, C_R, here under the
    /// step's own time law with the removal taken at every event's own
    /// time; and the most each errs by. It stands wherever a reader takes
    /// the uncut tables' lot.
    pub(super) fn whole(&self, x: i64) -> Result<(ContinuationLot, ContinuationLot)> {
        if x <= 0 {
            return Ok((ContinuationLot::default(), ContinuationLot::default()));
        }
        let (limit, (_, error)) = (self.limit(x)?, self.error(x)?);
        let at = self.require(x)? - 1;
        let ([fill_seconds, fill_error], [recede_seconds, recede_error]) =
            (self.fill_seconds[at], self.recede_seconds[at]);
        let lot =
            |kinds: &[f64; CAL_KINDS], fill_seconds: f64, recede_seconds: f64| ContinuationLot {
                fill: kinds[CAL_FILL],
                mark: kinds[CAL_MARK],
                fill_seconds,
                rest_seconds: kinds[CAL_REST],
                recede: kinds[CAL_RECEDE],
                recede_mark: kinds[CAL_RECEDE_MARK],
                recede_seconds,
            };
        Ok((
            lot(&limit, fill_seconds, recede_seconds),
            lot(&error, fill_error, recede_error),
        ))
    }

    /// The part of `whole` at x on which the step's first event is row
    /// `row` of the law (`QueueServiceLaw::events`): the lot's joint law
    /// with that row, at the row's own density of times, so the rows' parts
    /// sum to `whole`. It stands for the row's probability times
    /// `reference_cycle`, under the first row's joint event-time law.
    pub(super) fn whole_by_row(&self, row: usize, x: i64) -> Result<ContinuationLot> {
        if self.in_flight {
            return Err("the in-flight tables hold no limit".into());
        }
        if x <= 0 {
            return Ok(ContinuationLot::default());
        }
        if row >= self.rows {
            return Err("calendar tables read at a row outside the law".into());
        }
        let at = ((self.require(x)? - 1) * self.rows + row) * BY_ROW;
        let part = &self.by_row[at..at + BY_ROW];
        Ok(ContinuationLot {
            fill: part[0],
            mark: part[1],
            fill_seconds: part[2],
            rest_seconds: part[3],
            recede: part[4],
            recede_mark: part[5],
            recede_seconds: part[6],
        })
    }

    /// The error estimate of each kind at position x over all times in
    /// [0, V], and of its limit (`calendar_collocation`, "The estimate").
    /// It is an empirical estimate, not a strict certificate (final design
    /// §10): its parts are the proved ones (`proved`) and two embedded
    /// estimates, the interpolation's remainder (the fitted tail of the
    /// right side's coefficients, checked against four times the degree)
    /// and the time quadrature's Kronrod–Gauss difference. No certified
    /// remainder is computed, so no reading of these tables is certified.
    pub(super) fn error(&self, x: i64) -> Result<([f64; CAL_KINDS], [f64; CAL_KINDS])> {
        self.errors_of(&self.errors, x)
    }

    /// The proved part of `error` alone: the coefficient sum of the known
    /// polynomial difference, the rounding of its sums, the mass the panels
    /// leave past their end and the removal mixtures' tails, carried
    /// through the positions by the error equation. What the estimate would
    /// be were the embedded estimates zero; by itself no bound of the
    /// error.
    pub(super) fn proved(&self, x: i64) -> Result<([f64; CAL_KINDS], [f64; CAL_KINDS])> {
        self.errors_of(&self.proved_errors, x)
    }

    fn errors_of(&self, held: &[f64], x: i64) -> Result<([f64; CAL_KINDS], [f64; CAL_KINDS])> {
        let mut errors = ([0.0; CAL_KINDS], [0.0; CAL_KINDS]);
        if x <= 0 {
            return Ok(errors);
        }
        let at = (self.require(x)? - 1) * 2 * CAL_KINDS;
        errors.0.copy_from_slice(&held[at..at + CAL_KINDS]);
        errors
            .1
            .copy_from_slice(&held[at + CAL_KINDS..at + 2 * CAL_KINDS]);
        Ok(errors)
    }

    /// The kinds at any time: the interpolant in [0, V], each read within
    /// `error`'s estimate of the true table there. Past V it is the last
    /// node's value, which `error` does not cover: the true table goes on
    /// to its limit, at most the Keep tail at V further (`enclosed`).
    pub(super) fn at(&self, seconds: f64, x: i64) -> Result<[f64; CAL_KINDS]> {
        if x <= 0 || !(seconds > 0.0) {
            return Ok([0.0; CAL_KINDS]);
        }
        match self.reader(seconds) {
            Some(reader) => self.read(&reader, x),
            None => self.node(self.seconds.len(), x),
        }
    }

    /// The kinds at node g ≥ 1 and the most each errs by there: the bound
    /// of `error`, and for each end's probability (filled, ended by an
    /// improving or a receding change) also what the Keep tail leaves: the
    /// end by v lies within κ_g below the whole law's (`limit`: the lot's
    /// Keep phase is not over by v with at most κ_g, `keep_tail_bound`), so
    /// the true value lies in both intervals and the value held errs by at
    /// most its distance to the far end of their intersection.
    pub(super) fn enclosed(
        &self,
        node: usize,
        x: i64,
    ) -> Result<([f64; CAL_KINDS], [f64; CAL_KINDS])> {
        self.enclosed_of(node, x, false)
    }

    /// `enclosed` with the proved parts of the errors alone (`proved`).
    pub(super) fn enclosed_proved(
        &self,
        node: usize,
        x: i64,
    ) -> Result<([f64; CAL_KINDS], [f64; CAL_KINDS])> {
        self.enclosed_of(node, x, true)
    }

    fn enclosed_of(
        &self,
        node: usize,
        x: i64,
        proved: bool,
    ) -> Result<([f64; CAL_KINDS], [f64; CAL_KINDS])> {
        let value = self.node(node, x)?;
        if node == 0 || x <= 0 {
            return Ok((value, [0.0; CAL_KINDS]));
        }
        let (mut error, limit_error) = if proved {
            self.proved(x)?
        } else {
            self.error(x)?
        };
        if let Some(first) = self.first_event.get(node - 1) {
            // Each stopping event requires at least one physical event.
            for (kind, lower) in [
                (CAL_FILL, 0.0),
                (CAL_IMPROVE, first.improve_lower),
                (CAL_RECEDE, first.recede_lower),
            ] {
                let residual = Interval::new(lower, first.cdf_upper)?
                    .sub(Interval::point(value[kind]))?;
                error[kind] = error[kind].min(residual.lower.abs().max(residual.upper.abs()));
            }
            if !proved {
                // A working lot cannot terminate before the first event.
                let rest = self.holding_at_node(node)?;
                let residual = rest.sub(Interval::point(value[CAL_REST]))?;
                error[CAL_REST] = error[CAL_REST].min(residual.lower.abs().max(residual.upper.abs()));
            }
        }
        let Some(&tail) = self.keep_tails.get(node - 1) else {
            return Ok((value, error));
        };
        let limit = self.limit(x)?;
        for kind in [CAL_FILL, CAL_IMPROVE, CAL_RECEDE] {
            let low = (value[kind] - error[kind])
                .max(limit[kind] - limit_error[kind] - tail)
                .max(0.0);
            let high = (value[kind] + error[kind])
                .min(limit[kind] + limit_error[kind])
                .min(1.0);
            if low <= value[kind] && value[kind] <= high {
                error[kind] = (high - value[kind]).max(value[kind] - low);
            }
        }
        Ok((value, error))
    }

    /// The reads of any time in (0, V): the segment that holds it and its
    /// ℓ_j there (`read`). None at or past the last node (`node` reads it).
    pub(super) fn reader(&self, seconds: f64) -> Option<(usize, Vec<f64>)> {
        if !(seconds > 0.0) || seconds >= *self.seconds.last()? {
            return None;
        }
        let segment = self.grid.segment_of(seconds);
        let mut basis = vec![0.0; self.grid.order + 1];
        self.grid.basis(segment, seconds, &mut basis);
        Some((segment, basis))
    }

    /// Σ over the nodes g ≥ 1 of `weights[g − 1]` times the kinds of the lot
    /// at x there: a mixture of reads at several times, their `reader`
    /// weights gathered on the nodes.
    pub(super) fn mixed(&self, weights: &[f64], x: i64) -> Result<[f64; CAL_KINDS]> {
        let mut kinds = [0.0; CAL_KINDS];
        if x <= 0 {
            return Ok(kinds);
        }
        let first = (self.require(x)? - 1) * (self.seconds.len() + 1) * CAL_KINDS;
        for (node, &weight) in weights.iter().enumerate().take(self.seconds.len()) {
            if weight == 0.0 {
                continue;
            }
            let at = first + node * CAL_KINDS;
            for (kind, value) in self.values[at..at + CAL_KINDS].iter().enumerate() {
                kinds[kind] += weight * value;
            }
        }
        Ok(kinds)
    }

    /// The kinds of the lot at x at the time of `reader`.
    pub(super) fn read(&self, reader: &(usize, Vec<f64>), x: i64) -> Result<[f64; CAL_KINDS]> {
        let mut kinds = [0.0; CAL_KINDS];
        if x <= 0 {
            return Ok(kinds);
        }
        let first = (self.require(x)? - 1) * (self.seconds.len() + 1) * CAL_KINDS;
        for (j, &weight) in reader.1.iter().enumerate() {
            let node = reader.0 * self.grid.order + j;
            if node == 0 || weight == 0.0 {
                continue;
            }
            let at = first + (node - 1) * CAL_KINDS;
            for (kind, value) in self.values[at..at + CAL_KINDS].iter().enumerate() {
                kinds[kind] += weight * value;
            }
        }
        Ok(kinds)
    }

    pub(super) fn seconds(&self) -> &[f64] {
        &self.seconds
    }
}

/// The calendar tables of one side by collocation in logarithmic time with
/// an a-posteriori error estimate (final design §10, the time method;
/// #407 P0 A).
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
/// The error estimate (empirical: not a strict certificate, final design
/// §10). With R the right side above and D = T̂ − R[T̂] the defect of
/// the computed T̂, the error e = T̂ − T satisfies e = D + 𝒦e with the same
/// nonnegative kernel, so with ‖·‖ the largest absolute value over
/// v ∈ [0, V], π_x the mass of the lot's own reads and q_x the mass of the
/// reads of lower positions (π_x + q_x < 1: the order's own touch changes),
///   ‖e_x‖ ≤ (‖D_x‖ + q_x max_{y<x} ‖e_y‖ [+ c̄ max_{y≤x} ‖e^A_y‖]) / (1 − π_x),
/// the bracketed term for a kind that reads A (or E^R) through the price
/// change, c̄ the mass of |change| per step of the reads. This propagation
/// is a theorem.
///
/// ‖D_x‖ itself is not certified. What is published for it is put together
/// from parts of two standings, and the two are published apart
/// (`CalendarTables::proved` holds the first alone, `error` their sum).
/// Proved:
/// - D vanishes at the nodes. With g = R[T̂] on a segment and g₂ its
///   interpolant through the Lobatto points of twice the degree (the nodes,
///   where g = T̂, and the check points between them), T̂ − g₂ is a
///   polynomial and is at most the sum of the absolute values of its
///   Chebyshev coefficients over the whole segment;
/// - the mass the panels leave past their end and the removal mixtures'
///   tails, each times the table's size.
/// Embedded estimates (as `PointIntegrals::omitted` is one; they steer the
/// order and the panels and tell how good the tables are, and they are no
/// remainder bound):
/// - the interpolation's remainder g₂ − g (g is analytic on a segment, not
///   a polynomial): twice the tail of g's Chebyshev coefficients past the
///   degree, the tail estimated from g₂'s own coefficients by a
///   geometric decay fitted to them and carried on (in the loop below).
///   It is checked at every position against g₄, the interpolant
///   of four times the degree: g₄ − g₂ must lie within the remainder
///   taken. A kind whose coefficients do not decay, or whose check fails,
///   is published with the table's whole size as its error
///   (`CalendarTables::unresolved`): never cut to a smaller one;
/// - the time quadrature's error: the difference of the same sums under
///   the embedded 7-point Gauss rule, and the integrals' own left-out
///   bounds (`gauss_kronrod`, of the same kind).
/// A certificate would have to bound the true residual over the whole of
/// every segment, the quadrature's remainder, the inputs' errors and the
/// rounding; none of that is done here, so no reading of these tables is
/// certified and none may be passed on as a strict advantage. (A
/// first-order Lipschitz bound of D term by term is no way to one: D is a
/// difference of terms of slope O(1) in s, so it would need some 10⁵ check
/// points for 10⁻⁵; a certificate has to keep the known polynomial's
/// cancellation inside the residual.)
///
/// The limit v = ∞ (the whole Keep law under the same time law and the
/// same removal) is solved beside the nodes, with its own error and with F,
/// the time of the fill (`CalendarTables::whole`). The whole law by first
/// row preserves each row's joint event-time density.
///
/// Ends at `deadline` or the solver's resources where it has reached: the
/// tables then hold fewer positions.
#[allow(clippy::too_many_arguments)]
fn calendar_collocation(
    side: i8,
    in_flight: bool,
    rows: &[QueueEventRow],
    time: &StepTimeLaw<'_>,
    grid: &CalendarGrid,
    pmfs: &[ServicePmf],
    impacts: &[ServicePmf],
    abs_impacts: &[ServicePmf],
    removal: &QueueContinuationRemoval,
    positions: i64,
    deadline: Option<std::time::Instant>,
    work: &mut dyn SolverWork,
) -> Result<CalendarTables> {
    removal.validate()?;
    let classes = SideClasses::new(side, in_flight, rows, pmfs, impacts, abs_impacts)?;
    let (m, width, reads) = (classes.serving.len(), classes.width(), classes.reads());
    let (order, segments, nodes) = (grid.order, grid.segments(), grid.nodes());
    let last = *grid
        .breaks
        .last()
        .ok_or("calendar collocation lost its grid")?;
    let seconds = grid.seconds();
    let checks = grid.checks();
    let verifications = grid.verifications();
    // The panels of the step's time: [0, v₀], doubling to the horizon or
    // to where the survival is below binary64, each halved `halvings` times.
    let mut edges = vec![0.0_f64];
    let mut edge = time.scale;
    loop {
        // In flight no time past the grid's end is read: no limit is
        // solved, and a node at v reads the step's law before v alone.
        if in_flight && edge >= last && last < time.horizon {
            edges.push(last);
            break;
        }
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
    // Past the panels' end no continuous rows or time atoms are read.
    // In-flight tables have no uncut limit and need only reach the grid.
    let (beyond, beyond_seconds) = if whole || (in_flight && end >= last) {
        (0.0, Some(0.0))
    } else if let Some(law) = time.source {
        let (mass, seconds) = law.omitted_calendar_mass_and_seconds(rows, end, work)?;
        (mass, Some(seconds))
    } else {
        ((time.survival)(end).max(0.0), None)
    };
    let panels = edges.len() - 1;
    let propagation_end = if in_flight {
        last.min(time.horizon)
    } else {
        time.horizon
    };
    let propagation_support = time
        .source
        .and_then(|law| law.propagation_support(&classes, propagation_end, work).ok());
    let uniform_weights = propagation_support.as_ref().and_then(|support| {
        calendar_propagation_weights(support, 0, Interval::point(0.0), work).ok()
    });
    // The 15 Kronrod points on [−1, 1], increasing; the odd ones are the
    // 7 Gauss points.
    let mut rule = [(0.0_f64, 0.0_f64, 0.0_f64); 15];
    for (index, (&node, &weight)) in KRONROD_NODES.iter().zip(&KRONROD_WEIGHTS).enumerate() {
        let gauss = if index % 2 == 1 {
            GAUSS_WEIGHTS[index / 2]
        } else {
            0.0
        };
        rule[index] = (-node, weight, gauss);
        rule[14 - index] = (node, weight, gauss);
    }
    let kronrod_points: Vec<f64> = rule.iter().map(|point| point.0).collect();
    let gauss_points: Vec<f64> = rule
        .iter()
        .skip(1)
        .step_by(2)
        .map(|point| point.0)
        .collect();
    let (kronrod_weights, gauss_weights) = (
        lagrange_weights(&kronrod_points),
        lagrange_weights(&gauss_points),
    );
    // The quadrature points: each panel's 15, then the atoms through end.
    // Per point its time, its classes
    // times the Kronrod weight, and the Gauss weight over the Kronrod one.
    let atoms: Vec<&CalendarPiece> = time
        .atoms
        .iter()
        .filter(|atom| atom.mass > 0.0 && atom.seconds <= end)
        .collect();
    let points = 15 * panels + atoms.len();
    work.charge(points.saturating_mul(width + rows.len()))?;
    reserve_solver_items::<f64>(work, points.saturating_mul(width + 2))?;
    let mut point_seconds = Vec::with_capacity(points);
    let mut point_classes = vec![0.0_f64; points * width];
    let mut gauss_ratio = vec![0.0_f64; points];
    let mut pieces: Vec<CalendarPiece> = Vec::new();
    // Per point, each of its rows' own classes (their sum is the point's).
    // The rows of one source (the same trade, touch change and shift) are
    // the buckets of its time support and share its density, so a panel's
    // integrand is smooth across them while a narrow bucket may hold none
    // of the panel's points: a row's part of a panel is the integral of the
    // panel's interpolant over the row's own bucket, each point's density
    // at the weight ∫ ℓ_i over that bucket (the Kronrod rule on it, exact
    // for the interpolant) in place of the panel's weight.
    let mut point_rows: Vec<Vec<(usize, Vec<f64>)>> = Vec::with_capacity(points);
    let mut of_rows: Vec<(usize, Vec<f64>)> = Vec::new();
    let same_source = |a: &QueueEventRow, b: &QueueEventRow| {
        a.trade == b.trade && a.shift == b.shift && a.touch_changed == b.touch_changed
    };
    let buckets: Vec<(f64, f64)> = rows
        .iter()
        .map(|row| {
            let lower = rows
                .iter()
                .filter(|other| {
                    same_source(row, other)
                        && other.support_upper_seconds < row.support_upper_seconds
                })
                .map(|other| other.support_upper_seconds)
                .fold(0.0, f64::max);
            (lower, row.support_upper_seconds)
        })
        .collect();
    // A row's mates: itself and the other buckets of its source (rows of
    // the same kind whose supports overlap its own are another source's).
    let mates: Vec<Vec<usize>> = (0..rows.len())
        .map(|row| {
            (0..rows.len())
                .filter(|&other| {
                    other == row
                        || (same_source(&rows[row], &rows[other])
                            && (buckets[other].1 <= buckets[row].0
                                || buckets[row].1 <= buckets[other].0))
                })
                .collect()
        })
        .collect();
    work.charge(
        rows.len()
            .saturating_mul(rows.len())
            .saturating_add(panels.saturating_mul(rows.len()).saturating_mul(15 * 15)),
    )?;
    for panel in 0..panels {
        let (center, half) = (
            edges[panel].midpoint(edges[panel + 1]),
            (edges[panel + 1] - edges[panel]) / 2.0,
        );
        // ∫ ℓ_i over a part [lo, hi] of the panel, every point i.
        let mut parts: Vec<((f64, f64), [f64; 15])> = Vec::new();
        let mut part_weights = |lo: f64, hi: f64| -> [f64; 15] {
            if let Some(held) = parts.iter().find(|held| held.0 == (lo, hi)) {
                return held.1;
            }
            let (middle, reach) = (lo.midpoint(hi), (hi - lo) / 2.0);
            let (mut weights, mut basis) = ([0.0_f64; 15], [0.0_f64; 15]);
            for &(node, weight, _) in &rule {
                lagrange_basis(
                    &kronrod_points,
                    &kronrod_weights,
                    (middle + reach * node - center) / half,
                    &mut basis,
                );
                for (sum, &ell) in weights.iter_mut().zip(&basis) {
                    *sum += reach * weight * ell;
                }
            }
            parts.push(((lo, hi), weights));
            weights
        };
        for (index, &(node, weight, gauss)) in rule.iter().enumerate() {
            let (point, t) = (15 * panel + index, center + half * node);
            point_seconds.push(t);
            gauss_ratio[point] = gauss / weight;
            pieces.clear();
            (time.density)(t, &mut pieces)?;
            for piece in &pieces {
                classes.add(
                    &mut point_classes[point * width..(point + 1) * width],
                    piece,
                    half * weight,
                )?;
                let &(lower, upper) = buckets
                    .get(piece.row)
                    .ok_or("queue calendar piece outside the law's rows")?;
                if !(lower <= t && t < upper) {
                    return Err("Unknown: a row of the step's time law has density outside its bucket of the law's rows".into());
                }
                for &mate in &mates[piece.row] {
                    let (lo, hi) = (
                        buckets[mate].0.max(edges[panel]),
                        buckets[mate].1.min(edges[panel + 1]),
                    );
                    if !(lo < hi) {
                        continue;
                    }
                    let share = if lo == edges[panel] && hi == edges[panel + 1] {
                        half * weight
                    } else {
                        part_weights(lo, hi)[index]
                    };
                    let of_mate = CalendarPiece {
                        row: mate,
                        ..*piece
                    };
                    let mut own = vec![0.0_f64; width];
                    classes.add(&mut own, &of_mate, share)?;
                    of_rows.push((mate, own));
                }
            }
            point_rows.push(std::mem::take(&mut of_rows));
        }
    }
    for (index, atom) in atoms.iter().enumerate() {
        let point = 15 * panels + index;
        point_seconds.push(atom.seconds);
        gauss_ratio[point] = 1.0;
        classes.add(
            &mut point_classes[point * width..(point + 1) * width],
            atom,
            1.0,
        )?;
        let mut own = vec![0.0_f64; width];
        classes.add(&mut own, atom, 1.0)?;
        point_rows.push(vec![(atom.row, own)]);
    }
    if point_classes.iter().any(|value| !value.is_finite()) {
        return Err("Unknown: the step's time law is not finite".into());
    }
    // What each node and check point reads of them.
    let block = (order + 1) * reads + width;
    let dimension = 22 * block;
    let scales = vec![time.rate_bound * (1.0 + time.change_bound); dimension];
    let mut integrals_left_out = 0.0_f64;
    let mut targets: Vec<CalendarTarget> = Vec::with_capacity(4 * nodes);
    let mut basis = vec![0.0_f64; order + 1];
    for &v in seconds.iter().chain(&checks).chain(&verifications) {
        let mut target = CalendarTarget {
            seconds: v,
            products: Vec::new(),
            explicit: [Vec::new(), Vec::new()],
            direct: [Vec::new(), Vec::new()],
        };
        let mut left_out = 0.0_f64;
        for panel in 0..panels {
            let (a, b) = (edges[panel], edges[panel + 1]);
            if a >= v {
                break;
            }
            let mut cuts: Vec<f64> = grid.breaks[1..segments]
                .iter()
                .map(|&point| v - point)
                .filter(|&cut| cut > a && cut < b)
                .collect();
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
                let (total, omitted) = gauss_kronrod(
                    pair[0],
                    pair[1],
                    &scales,
                    work,
                    &mut |t, values: &mut [f64]| {
                        evaluations += 1;
                        pieces.clear();
                        cls.fill(0.0);
                        let filled = (time.density)(t, &mut pieces).and_then(|()| {
                            pieces
                                .iter()
                                .try_for_each(|piece| classes.add(&mut cls, piece, 1.0))
                        });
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
                                for (value, &class) in out[j * reads..(j + 1) * reads]
                                    .iter_mut()
                                    .zip(&cls[..reads])
                                {
                                    *value = weight * class;
                                }
                            }
                            for (value, &class) in out[(order + 1) * reads..].iter_mut().zip(&cls) {
                                *value = carry * class;
                            }
                        }
                    },
                )?;
                if let Some(reason) = failure {
                    return Err(reason);
                }
                work.charge(evaluations.saturating_mul(dimension) / 8)?;
                reserve_solver_items::<f64>(work, dimension)?;
                left_out = Interval::sum(
                    std::iter::once(Interval::point(left_out))
                        .chain(omitted.into_iter().map(Interval::point)),
                )?
                .upper;
                for slot in 0..22 {
                    let (rule_index, point) = if slot < 15 {
                        (0, 15 * panel + slot)
                    } else {
                        (1, 15 * panel + 2 * (slot - 15) + 1)
                    };
                    let part = &total[slot * block..(slot + 1) * block];
                    let (through, own) = part.split_at((order + 1) * reads);
                    match target.explicit[rule_index]
                        .iter_mut()
                        .find(|entry| entry.0 == point && entry.1 == segment)
                    {
                        Some(entry) => entry
                            .2
                            .iter_mut()
                            .zip(through)
                            .for_each(|(held, &add)| *held += add),
                        None => {
                            target.explicit[rule_index].push((point, segment, through.to_vec()))
                        }
                    }
                    match target.direct[rule_index]
                        .iter_mut()
                        .find(|entry| entry.0 == point)
                    {
                        Some(entry) => entry
                            .1
                            .iter_mut()
                            .zip(own)
                            .for_each(|(held, &add)| *held += add),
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
    // Each check point's ℓ_j in its own segment.
    let mut interpolation = vec![0.0_f64; nodes * (order + 1)];
    for (index, &v) in checks.iter().enumerate() {
        grid.basis(
            index / order,
            v,
            &mut interpolation[index * (order + 1)..(index + 1) * (order + 1)],
        );
    }
    let finer = 2 * order;
    // The Chebyshev coefficients a_k (those of k = 0 and the degree halved,
    // so a polynomial is at most Σ|a_k|) of the polynomial of degree
    // `degree` through values at its Lobatto points: row k, column j.
    let chebyshev = |degree: usize| -> Vec<f64> {
        let mut matrix = vec![0.0_f64; (degree + 1) * (degree + 1)];
        for k in 0..=degree {
            for j in 0..=degree {
                let ends = if k == 0 || k == degree { 0.5 } else { 1.0 }
                    * if j == 0 || j == degree { 0.5 } else { 1.0 };
                matrix[k * (degree + 1) + j] = ends * 2.0 / degree as f64
                    * (std::f64::consts::PI * (j * k) as f64 / degree as f64).cos();
            }
        }
        matrix
    };
    let (transform, finest_transform) = (chebyshev(finer), chebyshev(2 * finer));
    let enclosed_transform = calendar_chebyshev_transform(finer, work).ok();
    let enclosed_check_basis = enclosed_transform
        .as_deref()
        .and_then(|transform| calendar_check_basis(order, transform, work).ok());
    let enclosed_node_times = enclosed_transform
        .as_deref()
        .and_then(|transform| calendar_node_time_bounds(grid, transform, work).ok());
    let enclosed_unit_nodes = enclosed_transform.as_deref().and_then(|transform| {
        reserve_solver_items::<Interval>(work, order + 1).ok()?;
        calendar_unit_nodes(order, transform).ok()
    });
    let finite_mixture_coefficients = if enclosed_transform.is_some()
        && positions > removal.own_lots
        && removal.per_lot_rates[usize::from(side > 0)] > 0.0
    {
        calendar_mixture_coefficients(&targets, &point_classes, &classes, work).ok()
    } else {
        None
    };
    // A uniform bound on sample perturbations is multiplied by the L1 sum
    // of the exact transform to bound the resulting polynomial everywhere.
    let finite_mixture_transform = if finite_mixture_coefficients.is_some() {
        Interval::sum(enclosed_transform.iter().flatten().map(|entry| {
            Interval::point(entry.lower.abs().max(entry.upper.abs()))
        }))?.upper
    } else {
        0.0
    };
    // ℓ_j of the points of twice the degree at each verification point of
    // a segment (in the unit variable, the same for every segment).
    let finer_points = lobatto_points(finer);
    let finer_weights: Vec<f64> = (0..=finer)
        .map(|j| {
            (if j % 2 == 0 { 1.0 } else { -1.0 }) * if j == 0 || j == finer { 0.5 } else { 1.0 }
        })
        .collect();
    let finest_points = lobatto_points(2 * finer);
    let mut refinement = vec![0.0_f64; finer * (finer + 1)];
    for c in 0..finer {
        lagrange_basis(
            &finer_points,
            &finer_weights,
            finest_points[2 * c + 1],
            &mut refinement[c * (finer + 1)..(c + 1) * (finer + 1)],
        );
    }
    // The tables, per position: the node 0 (zero), the nodes, the limit;
    // per node the eight kinds and, per serving measure, the kinds read
    // through its quantity law (a trade that keeps the touch and does not
    // fill the lot leaves it at x − S with the trade's price change).
    let limit = nodes + 1;
    let per_node = CAL_KINDS * (1 + m);
    let stride = (nodes + 2) * per_node;
    let count =
        usize::try_from(positions.max(0)).map_err(|_| "queue continuation position overflow")?;
    let side_index = usize::from(side > 0);
    let keeps: Vec<bool> = (0..m)
        .map(|at| (0..points).any(|point| point_classes[point * width + classes.serve(at)] != 0.0))
        .collect();
    reserve_solver_buffers(
        work,
        &[
            (count.saturating_mul(stride), 8),
            (
                count.saturating_mul((nodes + 1) * CAL_KINDS + 2 * CAL_KINDS + 3 * m),
                8,
            ),
            (points.saturating_mul(stride + 3 * m + CAL_KINDS + 16), 8),
            (
                count
                    .saturating_mul(keeps.iter().filter(|&&keep| keep).count())
                    .saturating_mul((nodes + 1) * CAL_KINDS * 4),
                8,
            ),
            (4 * nodes * nodes + 2 * nodes * (finer + 1), 8),
        ],
    )?;
    let mut history = vec![0.0_f64; count * stride];
    let mut tails_history = vec![[0.0_f64; 3]; count * m];
    let mut values = vec![0.0_f64; count * (nodes + 1) * CAL_KINDS];
    let mut errors = vec![0.0_f64; count * 2 * CAL_KINDS];
    let mut proved_errors = vec![0.0_f64; count * 2 * CAL_KINDS];
    let mut series: Vec<Vec<Series>> = (0..m)
        .map(|at| {
            if keeps[at] {
                let ratio = pmfs[classes.serving[at]].ratio();
                (0..(nodes + 1) * CAL_KINDS)
                    .map(|_| {
                        let mut table = Series::new(ratio, 0.0);
                        table.reserve(count);
                        table
                    })
                    .collect()
            } else {
                Vec::new()
            }
        })
        .collect();
    let mut mixed = vec![0.0_f64; points * stride];
    let mut mixed_tails = vec![[0.0_f64; 3]; points * m.max(1)];
    let mut kept = vec![0.0_f64; points];
    let mut own = vec![[0.0_f64; 3]; points];
    let mut combined = vec![0.0_f64; points * (nodes + 2) * CAL_KINDS];
    let mut direct = vec![[0.0_f64; CAL_KINDS + 1]; points];
    let mut matrix = vec![0.0_f64; nodes * nodes];
    let mut solve_weights = Vec::new();
    let mut solve_defects = Vec::new();
    let mut check_defects = Vec::new();
    let mut solve_rest = Vec::new();
    if enclosed_transform.is_some()
        && reserve_solver_buffers(
            work,
            &[(nodes * nodes, 8), ((2 * nodes + 1) * CAL_KINDS + nodes, std::mem::size_of::<Interval>())],
        ).is_ok()
    {
        solve_weights.resize(nodes * nodes, 0.0);
        solve_defects.resize((nodes + 1) * CAL_KINDS, Interval::point(0.0));
        check_defects.resize(nodes * CAL_KINDS, Interval::point(0.0));
        solve_rest.resize(nodes, Interval::point(0.0));
    }
    let mut change_matrix = vec![0.0_f64; 2 * nodes * nodes];
    let mut right = vec![0.0_f64; nodes * CAL_KINDS];
    let mut solved = vec![0.0_f64; (nodes + 2) * CAL_KINDS];
    let mut column = vec![0.0_f64; nodes];
    let mut pivots = Vec::with_capacity(nodes);
    let mut defects = vec![0.0_f64; nodes * CAL_KINDS];
    // The right side R[T̂] at the check points and at the verification
    // points, and a segment's values and coefficients of one kind.
    let mut right_checks = vec![0.0_f64; nodes * CAL_KINDS];
    let mut right_finest = vec![0.0_f64; 2 * nodes * CAL_KINDS];
    let (mut sampled, mut series_of, mut finest_gap) = (
        vec![0.0_f64; finer + 1],
        vec![0.0_f64; finer + 1],
        vec![0.0_f64; 2 * finer + 1],
    );
    let mut unresolved = 0_usize;
    reserve_solver_items::<f64>(work, segments)?;
    let mut segment_defects = vec![0.0_f64; segments];
    // The whole law's time moments by end, F = E[time of the fill; filled]
    // and S_R = E[time of the end; a receding end] (the kinds `TIMED` they
    // read through the events' times): per position each one's value and,
    // per serving measure, its read through the quantity law (`timed`
    // entries a moment); the same mixed at each point; their series; and
    // (value, error) held.
    const TIMED: [usize; 2] = [CAL_FILL, CAL_RECEDE];
    let timed = 2 * (1 + m);
    let mut fill_history = vec![0.0_f64; count * timed];
    let mut fill_mixed = vec![0.0_f64; points * timed];
    let mut fill_series: Vec<Option<[Series; 2]>> = (0..m)
        .map(|at| {
            keeps[at].then(|| {
                let table = || {
                    let mut table = Series::new(pmfs[classes.serving[at]].ratio(), 0.0);
                    table.reserve(count);
                    table
                };
                [table(), table()]
            })
        })
        .collect();
    let mut fill_seconds = vec![[0.0_f64; 2]; count];
    let mut recede_seconds = vec![[0.0_f64; 2]; count];
    let mut fill_running = [0.0_f64; 2];
    // The whole law by the step's first row: per position and row, the
    // row's part of (W, C, F, D, R, C_R).
    reserve_solver_items::<f64>(
        work,
        count.saturating_mul(rows.len()).saturating_mul(BY_ROW),
    )?;
    let mut by_row = vec![0.0_f64; count * rows.len() * BY_ROW];
    let mut running = [[0.0_f64; CAL_KINDS]; 2];
    let mut proved_running = [[0.0_f64; CAL_KINDS]; 2];
    let mut limit_rest_span = 0.0_f64;
    let mut mixture_read_span = 1.0_f64;
    let mut limit_end_time_span = [0.0_f64; 2];
    let (mut worst_defect, mut worst_quadrature, mut worst_left_out) = (0.0_f64, 0.0_f64, 0.0_f64);
    // The kind a price-change kind reads through the change, and whether
    // through its absolute value.
    let through = [
        (CAL_MARK, CAL_FILL, 1),
        (CAL_RECEDE_MARK, CAL_RECEDE, 1),
        (CAL_ABS_MARK, CAL_FILL, 2),
        (CAL_ABS_RECEDE_MARK, CAL_RECEDE, 2),
    ];
    let mut mark_scale = 0.0_f64;
    let mut reached = 0_usize;
    let (mut settled, mut flight_scale) = (false, [0.0_f64; 2]);
    for x in 1..=count {
        if deadline.is_some_and(|end| std::time::Instant::now() >= end) {
            break;
        }
        let position = x as i64;
        // The lot's tails at x, and its reads through each quantity law.
        let here = (x - 1) * stride;
        for (at, &measure) in classes.serving.iter().enumerate() {
            tails_history[(x - 1) * m + at] = [
                pmfs[measure].tail(position),
                impacts[measure].tail(position),
                abs_impacts[measure].tail(position),
            ];
            if !keeps[at] {
                continue;
            }
            let (pmf, impact, abs_impact) =
                (&pmfs[measure], &impacts[measure], &abs_impacts[measure]);
            if let Some(tables) = &fill_series[at] {
                for (moment, table) in tables.iter().enumerate() {
                    fill_history[(x - 1) * timed + moment * (1 + m) + 1 + at] =
                        pmf.convolve(table, position, position - 1)?;
                }
            }
            for node in 1..=limit {
                let table = |kind: usize| &series[at][(node - 1) * CAL_KINDS + kind];
                let into = here + node * per_node + CAL_KINDS * (1 + at);
                for kind in 0..CAL_KINDS {
                    history[into + kind] = pmf.convolve(table(kind), position, position - 1)?;
                }
                for (kind, read, absolute) in through {
                    history[into + kind] += (if absolute == 2 { abs_impact } else { impact })
                        .convolve(table(read), position, position - 1)?;
                }
            }
        }
        // The removals before each point: K ~ Binomial(n, 1 − e^{−rt}),
        // the tables and tails mixed over x − K (the lot's own tables at
        // x, K = 0, are the unknowns: `kept` their weight).
        let ahead = (position - removal.own_lots).max(0);
        let per_lot = if ahead > 0 {
            removal.per_lot_rate(side_index, ahead)
        } else {
            0.0
        };
        let uniform = ahead == 0 || removal.per_lot_rates[side_index] == 0.0;
        let rate_bound = removal.per_lot_rate_enclosure(side_index, ahead).ok();
        let mut mixture_tail = Interval::point(0.0);
        let mut enclosed_mixture_error = Interval::point(0.0);
        let mut finite_mixture_error = Interval::point(0.0);
        let mut finite_mixture_fallback = Interval::point(0.0);
        let mut mixture_tail_seconds = Interval::point(0.0);
        let mut terms = 0_usize;
        let mut admitted = Ok(());
        for point in 0..if uniform { 1 } else { points } {
            let (weights, tail) = if uniform {
                (vec![(0_u64, 1.0)], 0.0)
            } else {
                // Every point is mixed to binary64 of its own weights, however
                // little mass it carries: what a mixture leaves out is mass
                // the lot's law loses (its ends no longer sum to one), and
                // the cycle built on the tables must keep the seconds held
                // equal to its ends' time moments to rounding
                // (`inventory`'s check of every cycle law). A window cut at ε
                // over the point's mass loses ε of the whole law at each
                // point, which adds up over the points and the positions to
                // more than that rounding (measured: 5e-13 against 3e-13).
                match removal_mixture(
                    ahead.unsigned_abs(),
                    -(-per_lot * point_seconds[point]).exp_m1(),
                    f64::EPSILON,
                    work,
                ) {
                    Ok(mixture) => mixture,
                    Err(reason) => {
                        admitted = Err(reason);
                        break;
                    }
                }
            };
            let sampled_mass = Interval::point(point_classes[point * width + classes.mass()]);
            let checked = if uniform {
                Some(0.0)
            } else {
                rate_bound.and_then(|rate| {
                    let exposure = rate.scale(point_seconds[point]).ok()?;
                    binomial_window_error(ahead.unsigned_abs(), exposure, &weights, work).ok()
                })
            };
            if let Some(bound) = checked {
                enclosed_mixture_error = enclosed_mixture_error.add(sampled_mass.scale(bound)?)?;
                if let Some(coefficients) = &finite_mixture_coefficients {
                    let weighted = Interval::point(coefficients[point]).scale(bound)?;
                    finite_mixture_error = finite_mixture_error.add(weighted)?;
                }
            }
            let omitted = sampled_mass.scale(checked.map_or(tail, |bound| bound.max(tail)))?;
            if checked.is_none() || finite_mixture_coefficients.is_none() {
                finite_mixture_fallback = finite_mixture_fallback.add(omitted)?;
            }
            mixture_tail = mixture_tail.add(omitted)?;
            mixture_tail_seconds = mixture_tail_seconds.add(omitted.scale(point_seconds[point])?)?;
            terms += weights.len();
            let into = &mut mixed[point * stride..(point + 1) * stride];
            into.fill(0.0);
            let tails = &mut mixed_tails[point * m.max(1)..(point + 1) * m.max(1)];
            tails.fill([0.0; 3]);
            kept[point] = 0.0;
            fill_mixed[point * timed..(point + 1) * timed].fill(0.0);
            for (removed, weight) in weights {
                let y = x - removed as usize;
                if removed == 0 {
                    kept[point] = weight;
                }
                for (value, &held) in fill_mixed[point * timed..(point + 1) * timed]
                    .iter_mut()
                    .zip(&fill_history[(y - 1) * timed..y * timed])
                {
                    *value += weight * held;
                }
                // Node 0 holds no table (every one is zero at v = 0).
                for (value, &held) in into[per_node..]
                    .iter_mut()
                    .zip(&history[(y - 1) * stride + per_node..y * stride])
                {
                    *value += weight * held;
                }
                for at in 0..m {
                    for (value, &held) in tails[at].iter_mut().zip(&tails_history[(y - 1) * m + at])
                    {
                        *value += weight * held;
                    }
                }
            }
        }
        let charged = admitted.and_then(|()| {
            work.charge(
                terms
                    .saturating_mul(nodes + 2)
                    .saturating_add(
                        points
                            .saturating_mul(2 * nodes)
                            .saturating_mul(order + nodes + 2),
                    )
                    .saturating_add(nodes * nodes * nodes / 3),
            )
        });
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
        // F's sums with each rule: its known part, the time-weighted reads
        // of A (known, and of the lot's own position), and the mass of the
        // time-weighted reads.
        let mut fill_sums = [[[0.0_f64; 3]; 2]; 2];
        let mut timed_mass = 0.0_f64;
        for point in 0..points {
            let c = &point_classes[point * width..(point + 1) * width];
            let from = &mixed[at_point(point) * stride..(at_point(point) + 1) * stride];
            let into = &mut combined
                [point * (nodes + 2) * CAL_KINDS..(point + 1) * (nodes + 2) * CAL_KINDS];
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
                    let (serve, read_through) = (
                        &c[classes.serve(at)..classes.serve(at) + 3],
                        &held[CAL_KINDS * (1 + at)..CAL_KINDS * (2 + at)],
                    );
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
            own[point] = [
                c[SideClasses::LEAVE] * stays,
                c[SideClasses::LEAVE + 1] * stays,
                c[SideClasses::LEAVE + 2] * stays,
            ];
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
                let scale = if rule_index == 0 {
                    1.0
                } else {
                    gauss_ratio[point]
                };
                if scale == 0.0 {
                    continue;
                }
                for kind in 0..CAL_KINDS {
                    sums[kind] += scale * (direct[point][kind] + into[limit * CAL_KINDS + kind]);
                }
                for part in 0..3 {
                    sums[CAL_KINDS + part] += scale * own[point][part];
                }
                let t = point_seconds[point];
                for (moment, &kind) in TIMED.iter().enumerate() {
                    let held = &fill_mixed[at_point(point) * timed + moment * (1 + m)
                        ..at_point(point) * timed + (moment + 1) * (1 + m)];
                    let mut reads = c[SideClasses::LEAVE] * held[0];
                    for at in 0..m {
                        reads += c[classes.serve(at)] * held[1 + at];
                    }
                    fill_sums[rule_index][moment][0] += scale
                        * (reads + t * (direct[point][kind] + into[limit * CAL_KINDS + kind]));
                    fill_sums[rule_index][moment][1] += scale * t * own[point][0];
                }
            }
            timed_mass += point_seconds[point]
                * (c[SideClasses::LEAVE] + (0..m).map(|at| c[classes.serve(at)]).sum::<f64>());
        }
        let denominator = 1.0 - own_mass;
        if !(denominator > 0.0) {
            return Err(
                "Unknown: the queue service law has no event that moves a resting lot".into(),
            );
        }
        // One time's sums over its points with one rule: the known right
        // side of each kind, the mass by the time, and per node the lot's
        // own reads (mass, change, |change|).
        let atom_shift = |seconds: f64, computed: f64, ideal: Interval| -> Result<Interval> {
            let included = |cutoff| f64::from(u8::from(seconds <= cutoff));
            let stored = included(computed);
            Interval::new(included(ideal.lower) - stored, included(ideal.upper) - stored)
        };
        let rest_with_time = |before_tail: f64, mass: f64, computed: f64,
                              time: Interval| -> Result<Interval> {
            let zero = Interval::point(0.0);
            let one = Interval::point(1.0);
            let mass = Interval::point(mass);
            let survival = one.sub(mass)?.max(zero);
            let mut adjusted = Interval::point(before_tail).add(time.mul(survival)?)?;
            let mut changed_mass = zero;
            for atom in &atoms {
                let shift = atom_shift(atom.seconds, computed, time)?;
                if shift == zero {
                    continue;
                }
                let delta = shift.scale(atom.mass)?;
                changed_mass = changed_mass.add(delta)?;
                // Restrict the time difference to the branch where the
                // inclusion indicator changed. Equality has zero payoff.
                let offset = Interval::point(atom.seconds).sub(time)?;
                let offset = if atom.seconds <= computed {
                    offset.max(zero)
                } else {
                    offset.min(zero)
                };
                adjusted = adjusted.add(delta.mul(offset)?)?;
            }
            if changed_mass == zero {
                return Ok(adjusted);
            }
            // max(1-m, 0) = 1-m + max(m-1, 0). The linear part
            // stays combined with the moment above even near m = 1.
            let excess = mass.sub(one)?.max(zero);
            let changed_excess = mass.add(changed_mass)?.sub(one)?.max(zero);
            adjusted.add(time.mul(changed_excess.sub(excess)?)?)
        };
        let gather = |target: &CalendarTarget,
                      rule_index: usize,
                      known: &mut [f64; CAL_KINDS + 1],
                      rows: &mut [Vec<f64>; 3]| -> f64 {
            *known = [0.0; CAL_KINDS + 1];
            for row in rows.iter_mut() {
                row.fill(0.0);
            }
            for (point, segment, ell) in &target.products {
                let scale = if rule_index == 0 {
                    1.0
                } else {
                    gauss_ratio[*point]
                };
                if scale == 0.0 {
                    continue;
                }
                for (value, &add) in known.iter_mut().zip(&direct[*point]) {
                    *value += scale * add;
                }
                let from = &combined
                    [point * (nodes + 2) * CAL_KINDS..(point + 1) * (nodes + 2) * CAL_KINDS];
                for (j, &weight) in ell.iter().enumerate() {
                    let node = segment * order + j;
                    if node == 0 || weight == 0.0 {
                        continue;
                    }
                    let weight = scale * weight;
                    for (value, &add) in known[..CAL_KINDS]
                        .iter_mut()
                        .zip(&from[node * CAL_KINDS..(node + 1) * CAL_KINDS])
                    {
                        *value += weight * add;
                    }
                    for (row, &part) in rows.iter_mut().zip(&own[*point]) {
                        row[node - 1] += weight * part;
                    }
                }
            }
            for (point, weights) in &target.direct[rule_index] {
                let tails =
                    &mixed_tails[at_point(*point) * m.max(1)..at_point(*point) * m.max(1) + m];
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
                    let (w, held) = (
                        &weights[j * reads..(j + 1) * reads],
                        &from[node * per_node..(node + 1) * per_node],
                    );
                    for kind in 0..CAL_KINDS {
                        known[kind] += w[SideClasses::LEAVE] * held[kind];
                    }
                    for (kind, read, absolute) in through {
                        known[kind] += w[SideClasses::LEAVE + absolute] * held[read];
                    }
                    for at in 0..m {
                        let (serve, read_through) = (
                            &w[classes.serve(at)..classes.serve(at) + 3],
                            &held[CAL_KINDS * (1 + at)..CAL_KINDS * (2 + at)],
                        );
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
            let before_tail = known[CAL_REST];
            known[CAL_REST] += target.seconds * (1.0 - known[CAL_KINDS]).max(0.0);
            before_tail
        };
        // The node equations.
        let mut known = [0.0_f64; CAL_KINDS + 1];
        let mut node_rows = [
            vec![0.0_f64; nodes],
            vec![0.0_f64; nodes],
            vec![0.0_f64; nodes],
        ];
        for g in 0..nodes {
            let before_tail = gather(&targets[g], 0, &mut known, &mut node_rows);
            if !solve_rest.is_empty() {
                let time = enclosed_node_times.as_ref().map_or(
                    Interval::point(targets[g].seconds), |times| times[2 * g + 1],
                );
                solve_rest[g] = rest_with_time(before_tail, known[CAL_KINDS], targets[g].seconds, time)?;
            }
            right[g * CAL_KINDS..(g + 1) * CAL_KINDS].copy_from_slice(&known[..CAL_KINDS]);
            for h in 0..nodes {
                matrix[g * nodes + h] = if g == h { 1.0 } else { 0.0 } - node_rows[0][h];
                change_matrix[g * nodes + h] = node_rows[1][h];
                change_matrix[nodes * nodes + g * nodes + h] = node_rows[2][h];
            }
            if !solve_weights.is_empty() {
                solve_weights[g * nodes..(g + 1) * nodes].copy_from_slice(&node_rows[0]);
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
                    + (0..nodes)
                        .map(|h| changes[g * nodes + h] * solved[(h + 1) * CAL_KINDS + read])
                        .sum::<f64>();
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
                    Some(held) => {
                        sums[kind]
                            + sums[CAL_KINDS + absolute] * held[read]
                            + sums[CAL_KINDS] * held[kind]
                    }
                };
            }
            out
        };
        let whole_law = limit_of(&limit_sums[0], None);
        limit_rest_span = limit_rest_span.max(whole_law[CAL_REST].abs());
        solved[limit * CAL_KINDS..(limit + 1) * CAL_KINDS].copy_from_slice(&whole_law);
        let by_gauss = limit_of(&limit_sums[1], Some(&whole_law));
        let end_times: [f64; 2] = std::array::from_fn(|moment| {
            (fill_sums[0][moment][0] + fill_sums[0][moment][1] * whole_law[TIMED[moment]])
                / (1.0 - limit_sums[0][CAL_KINDS])
        });
        let end_times_by_gauss: [f64; 2] = std::array::from_fn(|moment| {
            fill_sums[1][moment][0]
                + fill_sums[1][moment][1] * whole_law[TIMED[moment]]
                + limit_sums[1][CAL_KINDS] * end_times[moment]
        });
        let fill_time = end_times[0];
        if solved.iter().chain(&end_times).any(|value| !value.is_finite()) {
            return Err("Unknown: the calendar tables are not finite".into());
        }
        if finite_mixture_coefficients.is_some() {
            // The affine terms that depend on removals read these stored
            // samples. For K=0 the stored own table is still in `solved`.
            mixture_read_span = history[here..here + stride]
                .iter()
                .chain(&solved)
                .chain(tails_history[(x - 1) * m..x * m].iter().flatten())
                .map(|value| value.abs())
                .fold(mixture_read_span, f64::max);
            finite_mixture_error = finite_mixture_error
                .scale(mixture_read_span)?
                .scale(finite_mixture_transform)?;
        }
        let enclosed_transform = enclosed_transform.as_deref().filter(|_| {
            !solve_weights.is_empty()
                && work.charge(
                    segments.saturating_mul(CAL_KINDS).saturating_mul(finer + 1)
                        .saturating_mul(finer + 1)
                        .saturating_add(nodes.saturating_mul(nodes).saturating_mul(24))
                        .saturating_add(nodes.saturating_mul(atoms.len()).saturating_mul(4))
                        .saturating_add(
                            if enclosed_node_times.is_some() && enclosed_unit_nodes.is_some() {
                                nodes.saturating_mul(2)
                                    .saturating_mul(atoms.len())
                                    .saturating_mul(segments)
                                    .saturating_mul(order + 1)
                                    .saturating_mul(order + 1 + CAL_KINDS)
                            } else {
                                0
                            },
                        )
                        .saturating_add(nodes.saturating_mul(order + 1).saturating_mul(CAL_KINDS)),
                ).is_ok()
        });
        let subtract_affine_reads = |residual: &mut [Interval], weights: &[f64],
                                     changes: [&[f64]; 2]| -> Result<()> {
            for (h, &weight) in weights.iter().enumerate() {
                let held = &solved[(h + 1) * CAL_KINDS..(h + 2) * CAL_KINDS];
                for kind in 0..CAL_KINDS {
                    residual[kind] =
                        residual[kind].sub(Interval::point(weight).scale(held[kind])?)?;
                }
                for (kind, read, absolute) in through {
                    residual[kind] = residual[kind]
                        .sub(Interval::point(changes[absolute - 1][h]).scale(held[read])?)?;
                }
            }
            Ok(())
        };
        // At a crossing the direct atom payoff changes discontinuously.
        // Holding is accounted for in rest_with_time. Continuation starts
        // at zero; its variation with remaining time is a separate error.
        let subtract_atom_jumps = |residual: &mut [Interval], computed: f64,
                                   ideal: Interval| -> Result<()> {
            for (index, atom) in atoms.iter().enumerate() {
                let shift = atom_shift(atom.seconds, computed, ideal)?;
                if shift == Interval::point(0.0) {
                    continue;
                }
                let payoff = &direct[15 * panels + index];
                for kind in 0..CAL_KINDS {
                    if kind != CAL_REST {
                        residual[kind] = residual[kind].sub(shift.scale(payoff[kind])?)?;
                    }
                }
            }
            Ok(())
        };
        let subtract_atom_continuation = |residual: &mut [Interval], target: &CalendarTarget,
                                         ideal: Interval, unit_nodes: &[Interval]| -> Result<()> {
            let zero = Interval::point(0.0);
            let one = Interval::point(1.0);
            let node_payoff = |point: usize, node: usize, kind: usize| -> Result<Interval> {
                let held = &solved[node * CAL_KINDS..(node + 1) * CAL_KINDS];
                let mut value = Interval::point(combined[(point * (nodes + 2) + node) * CAL_KINDS + kind])
                    .add(Interval::point(own[point][0]).scale(held[kind])?)?;
                if let Some(&(_, read, mark)) = through.iter().find(|entry| entry.0 == kind) {
                    value = value.add(Interval::point(own[point][mark]).scale(held[read])?)?;
                }
                Ok(value)
            };
            for (index, atom) in atoms.iter().enumerate() {
                if ideal.upper < atom.seconds && target.seconds < atom.seconds {
                    continue;
                }
                let point = 15 * panels + index;
                let mut stored = [zero; CAL_KINDS];
                // Full-panel points are appended in order, then atoms.
                if let Ok(at) = target.products.binary_search_by_key(&point, |entry| entry.0) {
                    let (_, segment, basis) = &target.products[at];
                    for (j, &weight) in basis.iter().enumerate() {
                        let node = segment * order + j;
                        for (kind, value) in stored.iter_mut().enumerate() {
                            *value = value.add(node_payoff(point, node, kind)?.scale(weight)?)?;
                        }
                    }
                }
                let remaining = ideal.sub(Interval::point(atom.seconds))?;
                let mut mapped = (ideal.lower < atom.seconds).then_some([zero; CAL_KINDS]);
                if ideal.upper >= atom.seconds {
                    for (segment, ends) in grid.breaks.windows(2).enumerate() {
                        let lo = remaining.lower.max(ends[0]);
                        let hi = remaining.upper.min(ends[1]);
                        if lo > hi {
                            continue;
                        }
                        let origin = Interval::point(ends[0]);
                        let scale = Interval::point(grid.scale);
                        let log_time = |time: Interval| {
                            time.sub(origin)?.max(zero).div_positive(scale)?.add(one)?.ln()
                        };
                        let z = log_time(Interval::new(lo, hi)?)?
                            .div_positive(log_time(Interval::point(ends[1]))?)?.probability()?;
                        let mut read = [zero; CAL_KINDS];
                        for (j, &at) in unit_nodes.iter().enumerate() {
                            let mut basis = one;
                            for (k, &other) in unit_nodes.iter().enumerate() {
                                if j == k {
                                    continue;
                                }
                                let factor = if j > k {
                                    z.sub(other)?.div_positive(at.sub(other)?)?
                                } else {
                                    other.sub(z)?.div_positive(other.sub(at)?)?
                                };
                                basis = basis.mul(factor)?;
                            }
                            let node = segment * order + j;
                            for (kind, value) in read.iter_mut().enumerate() {
                                *value = value.add(basis.mul(node_payoff(point, node, kind)?)?)?;
                            }
                        }
                        mapped = Some(mapped.map_or(read, |prior| {
                            std::array::from_fn(|kind| prior[kind].hull(read[kind]))
                        }));
                    }
                }
                let mapped = mapped.ok_or("Unknown: mapped atom continuation outside calendar grid")?;
                for kind in 0..CAL_KINDS {
                    residual[kind] = residual[kind].sub(mapped[kind].sub(stored[kind])?)?;
                }
            }
            Ok(())
        };
        // The defect at the check points, and the rules' difference there.
        let mut quadrature = [0.0_f64; CAL_KINDS];
        let mut limit_quadrature = [0.0_f64; CAL_KINDS];
        for kind in 0..CAL_KINDS {
            limit_quadrature[kind] = (whole_law[kind] - by_gauss[kind]).abs();
        }
        for c in 0..nodes {
            let target = &targets[nodes + c];
            let segment = c / order;
            let ell = &interpolation[c * (order + 1)..(c + 1) * (order + 1)];
            let enclosed_ell = enclosed_check_basis.as_ref().map(|basis| {
                let check = c % order;
                &basis[check * (order + 1)..(check + 1) * (order + 1)]
            });
            let mut read = [[0.0_f64; CAL_KINDS]; 2];
            for (rule_index, out) in read.iter_mut().enumerate() {
                let before_tail = gather(target, rule_index, &mut known, &mut node_rows);
                if rule_index == 0 && enclosed_transform.is_some() {
                    let residual = &mut check_defects[c * CAL_KINDS..(c + 1) * CAL_KINDS];
                    for kind in 0..CAL_KINDS {
                        let mut value = Interval::point(0.0);
                        for (j, &weight) in ell.iter().enumerate() {
                            let held = solved[(segment * order + j) * CAL_KINDS + kind];
                            let weight = enclosed_ell.map_or(Interval::point(weight), |row| row[j]);
                            value = value.add(weight.scale(held)?)?;
                        }
                        let rhs = if kind == CAL_REST {
                            let time = enclosed_node_times.as_ref().map_or(
                                Interval::point(target.seconds), |times| times[2 * c],
                            );
                            rest_with_time(before_tail, known[CAL_KINDS], target.seconds, time)?
                        } else {
                            Interval::point(known[kind])
                        };
                        residual[kind] = value.sub(rhs)?;
                    }
                    subtract_affine_reads(residual, &node_rows[0], [&node_rows[1], &node_rows[2]])?;
                    if let Some(times) = &enclosed_node_times {
                        subtract_atom_jumps(residual, target.seconds, times[2 * c])?;
                        if let Some(unit_nodes) = &enclosed_unit_nodes {
                            subtract_atom_continuation(residual, target, times[2 * c], unit_nodes)?;
                        }
                    }
                }
                out.copy_from_slice(&known[..CAL_KINDS]);
                for h in 0..nodes {
                    let held = &solved[(h + 1) * CAL_KINDS..(h + 2) * CAL_KINDS];
                    for kind in 0..CAL_KINDS {
                        out[kind] += node_rows[0][h] * held[kind];
                    }
                    for (kind, from, absolute) in through {
                        out[kind] += node_rows[absolute][h] * held[from];
                    }
                }
            }
            for kind in 0..CAL_KINDS {
                let value: f64 = ell
                    .iter()
                    .enumerate()
                    .filter(|&(j, _)| segment * order + j > 0)
                    .map(|(j, &weight)| weight * solved[(segment * order + j) * CAL_KINDS + kind])
                    .sum();
                defects[c * CAL_KINDS + kind] = value - read[0][kind];
                right_checks[c * CAL_KINDS + kind] = read[0][kind];
                quadrature[kind] = quadrature[kind].max((read[0][kind] - read[1][kind]).abs());
            }
        }
        // The right side at the verification points (the Kronrod rule).
        for c in 0..2 * nodes {
            gather(&targets[2 * nodes + c], 0, &mut known, &mut node_rows);
            let out = &mut right_finest[c * CAL_KINDS..(c + 1) * CAL_KINDS];
            out.copy_from_slice(&known[..CAL_KINDS]);
            for h in 0..nodes {
                let held = &solved[(h + 1) * CAL_KINDS..(h + 2) * CAL_KINDS];
                for kind in 0..CAL_KINDS {
                    out[kind] += node_rows[0][h] * held[kind];
                }
                for (kind, from, absolute) in through {
                    out[kind] += node_rows[absolute][h] * held[from];
                }
            }
        }
        // ‖D_x‖ of each kind, over the segments (see above). With g = R[T̂]
        // on a segment and g₂ the diagnostic interpolant of twice the
        // degree. The interval diagnostic reevaluates the stored affine
        // equations at the solve and check nodes. At a check node the
        // left-hand polynomial can use the exact Lobatto basis; the
        // gathered right-hand coefficients still use the computed time.
        // The point estimator uses T̂ at the solve nodes.
        // - g₂ − g, the interpolation's remainder, is at most twice the
        //   sum of g's coefficients past the degree. That tail is estimated
        //   from g₂'s own coefficients: a geometric decay is fitted to
        //   them and carried on past the degree (below). An estimate, not
        //   a theorem;
        // - the estimate is checked: g at the verification points gives g₄,
        //   the interpolant of four times the degree, and g₄ − g₂ (a
        //   polynomial, bounded by its coefficients' sum) must lie within
        //   the remainder taken.
        // A kind whose coefficients do not decay (r ≥ 1), or whose check
        // fails, has no bound here: its error is the table's whole size.
        if enclosed_transform.is_some() {
            for (g, weights) in solve_weights.chunks_exact(nodes).enumerate() {
                let mut residual = [Interval::point(0.0); CAL_KINDS];
                for kind in 0..CAL_KINDS {
                    let rhs = if kind == CAL_REST {
                        solve_rest[g]
                    } else {
                        Interval::point(right[g * CAL_KINDS + kind])
                    };
                    residual[kind] = Interval::point(solved[(g + 1) * CAL_KINDS + kind]).sub(rhs)?;
                }
                subtract_affine_reads(&mut residual, weights, [
                    &change_matrix[g * nodes..(g + 1) * nodes],
                    &change_matrix[(nodes + g) * nodes..(nodes + g + 1) * nodes],
                ])?;
                if let Some(times) = &enclosed_node_times {
                    subtract_atom_jumps(&mut residual, targets[g].seconds, times[2 * g + 1])?;
                    if let Some(unit_nodes) = &enclosed_unit_nodes {
                        subtract_atom_continuation(&mut residual, &targets[g], times[2 * g + 1], unit_nodes)?;
                    }
                }
                solve_defects[(g + 1) * CAL_KINDS..(g + 2) * CAL_KINDS]
                    .copy_from_slice(&residual);
            }
        }
        let mut defect = [0.0_f64; CAL_KINDS];
        let mut proved_defect = [0.0_f64; CAL_KINDS];
        let mut unbounded = [false; CAL_KINDS];
        for segment in 0..segments {
            for kind in 0..CAL_KINDS {
                let at_node = |i: usize| {
                    if segment * order + i == 0 {
                        0.0
                    } else {
                        solved[(segment * order + i) * CAL_KINDS + kind]
                    }
                };
                let mut polynomial = 0.0_f64;
                for j in 0..=finer {
                    sampled[j] = if j % 2 == 0 {
                        at_node(j / 2)
                    } else {
                        right_checks[(segment * order + j / 2) * CAL_KINDS + kind]
                    };
                }
                let mut size = 0.0_f64;
                for k in 0..=finer {
                    series_of[k] = (0..=finer)
                        .map(|j| transform[k * (finer + 1) + j] * sampled[j])
                        .sum::<f64>()
                        .abs();
                    size += series_of[k];
                    polynomial += (0..order)
                        .map(|c| {
                            transform[k * (finer + 1) + 2 * c + 1]
                                * defects[(segment * order + c) * CAL_KINDS + kind]
                        })
                        .sum::<f64>()
                        .abs();
                }
                // Below the rounding of the sums nothing is resolved: a
                // value of the right side is a sum over the points and a
                // segment's nodes of products of the table's size, and a
                // coefficient sum takes twice the largest of them per
                // coefficient.
                let floor =
                    f64::EPSILON * size * (2 * (2 * finer + 1) * points * (order + 1)) as f64;
                let enclosed_polynomial = if let Some(coefficients) = &enclosed_transform {
                    let mut bound = Interval::point(0.0);
                    for row in coefficients.chunks_exact(finer + 1) {
                        let mut coefficient = Interval::point(0.0);
                        for (j, &weight) in row.iter().enumerate() {
                            let at = (segment * order + j / 2) * CAL_KINDS + kind;
                            let residual = if j % 2 == 0 {
                                solve_defects[at]
                            } else {
                                check_defects[at]
                            };
                            coefficient = coefficient.add(weight.mul(residual)?)?;
                        }
                        bound = bound.add(Interval::point(
                            coefficient.lower.abs().max(coefficient.upper.abs()),
                        ))?;
                    }
                    bound.upper
                } else {
                    0.0
                };
                proved_defect[kind] = proved_defect[kind].max(enclosed_polynomial);
                let polynomial = polynomial.max(enclosed_polynomial);
                // The decay: the least-squares slope of ln e_k over k, e_k
                // the largest coefficient from k on (the coefficients
                // themselves are not monotone), where e_k is above the
                // rounding of the sums; then the least geometric sequence
                // of that ratio above every coefficient. The low
                // coefficients, which do not decay yet, only make the
                // fitted ratio and the sequence larger. Coefficients
                // already at the rounding have no tail to estimate: the
                // floor stands for it.
                let mut envelope = 0.0_f64;
                let (mut held, mut sum_k, mut sum_log, mut sum_kk, mut sum_k_log) =
                    (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
                for k in (0..=finer).rev() {
                    envelope = envelope.max(series_of[k]);
                    if envelope > floor {
                        let (at, log) = (k as f64, envelope.ln());
                        held += 1.0;
                        sum_k += at;
                        sum_log += log;
                        sum_kk += at * at;
                        sum_k_log += at * log;
                    }
                }
                let remainder = if held < 2.0 {
                    0.0
                } else {
                    let ratio = ((held * sum_k_log - sum_k * sum_log)
                        / (held * sum_kk - sum_k * sum_k))
                        .exp();
                    if ratio < 1.0 {
                        let above = (0..=finer)
                            .map(|k| series_of[k] * ratio.powi(finer as i32 - k as i32))
                            .fold(0.0, f64::max);
                        2.0 * above * ratio / (1.0 - ratio)
                    } else {
                        f64::INFINITY
                    }
                };
                finest_gap.fill(0.0);
                for c in 0..finer {
                    let interpolated: f64 = refinement[c * (finer + 1)..(c + 1) * (finer + 1)]
                        .iter()
                        .zip(&sampled)
                        .map(|(weight, value)| weight * value)
                        .sum();
                    finest_gap[2 * c + 1] =
                        right_finest[(segment * finer + c) * CAL_KINDS + kind] - interpolated;
                }
                let verified: f64 = (0..=2 * finer)
                    .map(|k| {
                        (0..finer)
                            .map(|c| {
                                finest_transform[k * (2 * finer + 1) + 2 * c + 1]
                                    * finest_gap[2 * c + 1]
                            })
                            .sum::<f64>()
                            .abs()
                    })
                    .sum();
                // The check cannot see below what the right side's values
                // themselves err by (the time quadrature's embedded
                // difference), each of which a coefficient sum takes twice
                // per coefficient at most.
                let unseen = floor + (2 * (2 * finer + 1)) as f64 * quadrature[kind];
                if remainder.is_finite() && verified <= remainder + unseen {
                    // The remainder taken stands for g − g₄; what was seen
                    // of g₄ − g₂ is counted with it (the check lets it pass
                    // the remainder by `unseen`, which is no part of any
                    // estimate otherwise).
                    let local = polynomial + remainder + verified + floor;
                    defect[kind] = defect[kind].max(local);
                    if matches!(kind, CAL_FILL | CAL_IMPROVE | CAL_RECEDE) {
                        segment_defects[segment] = segment_defects[segment].max(local);
                    }
                    proved_defect[kind] = proved_defect[kind].max(polynomial + floor);
                } else {
                    unbounded[kind] = true;
                    if matches!(kind, CAL_FILL | CAL_IMPROVE | CAL_RECEDE) {
                        segment_defects[segment] = f64::INFINITY;
                    }
                    proved_defect[kind] = proved_defect[kind].max(polynomial + floor);
                }
            }
        }
        // What the quadratures leave out, per unit of a table's size: the
        // mass past the panels, the integrals' own bounds, the mixtures'
        // tails. A probability is at most 1, D at most the time, a price
        // change at most the whole law's |C|⁺ + |C^R|⁺.
        let omitted_mass = mixture_tail.add(Interval::point(beyond))?;
        let share = omitted_mass.add(Interval::point(integrals_left_out))?.upper;
        let finite_share = finite_mixture_fallback
            .add(Interval::point(beyond))?
            .add(Interval::point(integrals_left_out))?
            .upper;
        // For the uncut holding equation the omitted integrand is event
        // time plus the approximate continuation at a nonincreasing
        // queue position. Bound these contributions separately.
        let partial_limit_mass = enclosed_mixture_error.add(Interval::point(beyond))?;
        let limit_rest_omission = |mass: Interval| -> Result<Option<Interval>> {
            beyond_seconds
                .map(|seconds| mass.scale(limit_rest_span)?.add(Interval::point(seconds)))
                .transpose()
        };
        // In flight |C|⁺ does not fall in the time: its value at the last
        // node is the table's size.
        mark_scale = mark_scale.max(if in_flight {
            solved[nodes * CAL_KINDS + CAL_ABS_MARK].abs()
        } else {
            whole_law[CAL_ABS_MARK].abs() + whole_law[CAL_ABS_RECEDE_MARK].abs()
        });
        let size = |kind: usize, time: f64| match kind {
            CAL_FILL | CAL_IMPROVE | CAL_RECEDE => 1.0,
            CAL_REST => time,
            _ => mark_scale,
        };
        // A kind without a bound between its nodes errs by no more than
        // the table's whole size and the values held.
        for kind in 0..CAL_KINDS {
            if unbounded[kind] {
                unresolved += 1;
                defect[kind] = size(kind, last)
                    + (1..=nodes)
                        .map(|node| solved[node * CAL_KINDS + kind].abs())
                        .fold(0.0, f64::max);
            }
        }
        let weights = if ahead == 0 || removal.per_lot_rates[side_index] == 0.0 {
            uniform_weights
        } else {
            propagation_support.as_ref().and_then(|support| {
                let rate = removal.per_lot_rate_enclosure(side_index, ahead).ok()?;
                calendar_propagation_weights(support, ahead, rate, work).ok()
            })
        };
        // Keep both diagnostics on the same coefficients. They still
        // include residual terms whose quadrature is only empirical.
        let (propagation_denominator, propagation_lower, propagation_change, propagation_time) =
            weights.filter(|weights| weights.gap > 0.0).map_or(
                (denominator, lower_mass, change_mass, timed_mass),
                |weights| {
                    (
                        weights.gap.min(denominator),
                        weights.lower.max(lower_mass),
                        weights.change.max(change_mass),
                        weights.seconds.max(timed_mass),
                    )
                },
            );
        let propagate = |residual: Interval, lower_error: f64, cross: Interval| -> Result<f64> {
            Ok(residual
                .add(Interval::point(propagation_lower).scale(lower_error)?)?
                .add(cross)?
                .div_positive(Interval::point(propagation_denominator))?
                .upper)
        };
        let mut error = [[0.0_f64; CAL_KINDS]; 2];
        let mut proved = [[0.0_f64; CAL_KINDS]; 2];
        // The partial diagnostic excludes the embedded residual terms.
        // Neither diagnostic encloses the full residual.
        let zero_residual = [0.0; CAL_KINDS];
        for (estimates, prior, defects, rules, mass, rest_omission) in [
            (
                &mut error,
                &running,
                [&defect, &zero_residual],
                [&quadrature, &limit_quadrature],
                [finite_share, share],
                limit_rest_omission(omitted_mass)?,
            ),
            (
                &mut proved,
                &proved_running,
                [&proved_defect, &zero_residual],
                [&zero_residual; 2],
                [beyond, partial_limit_mass.upper],
                limit_rest_omission(partial_limit_mass)?,
            ),
        ] {
            for (which, time) in [last, whole_law[CAL_REST].abs()].into_iter().enumerate() {
                let residual = |kind: usize| -> Result<Interval> {
                    let omitted = if which == 1 && kind == CAL_REST {
                        rest_omission
                    } else {
                        None
                    };
                    let omitted = match omitted {
                        Some(bound) => bound,
                        None => Interval::point(mass[which]).scale(size(kind, time))?,
                    };
                    let finite_mixture = if which == 0 {
                        finite_mixture_error
                    } else {
                        Interval::point(0.0)
                    };
                    Interval::point(defects[which][kind])
                        .add(Interval::point(rules[which][kind]))?
                        .add(omitted)
                        .and_then(|bound| bound.add(finite_mixture))
                };
                for kind in [CAL_FILL, CAL_REST, CAL_IMPROVE, CAL_RECEDE] {
                    estimates[which][kind] =
                        propagate(residual(kind)?, prior[which][kind], Interval::point(0.0))?;
                }
                for (kind, read, _) in through {
                    let cross = Interval::point(propagation_change)
                        .scale(prior[which][read].max(estimates[which][read]))?;
                    estimates[which][kind] = propagate(residual(kind)?, prior[which][kind], cross)?;
                }
            }
        }
        for (prior, current) in proved_running.iter_mut().zip(proved) {
            for (bound, error) in prior.iter_mut().zip(current) {
                *bound = bound.max(error);
            }
        }
        proved_errors[(x - 1) * 2 * CAL_KINDS..(x - 1) * 2 * CAL_KINDS + CAL_KINDS]
            .copy_from_slice(&proved[0]);
        proved_errors[(x - 1) * 2 * CAL_KINDS + CAL_KINDS..x * 2 * CAL_KINDS]
            .copy_from_slice(&proved[1]);
        // The lot rests, fills or ends: at every node A + E^I + E^R lies
        // in [0, 1] to the three bounds together. A position whose tables
        // do not is published without a bound (the tables' whole size),
        // never silently.
        let ends = [CAL_FILL, CAL_IMPROVE, CAL_RECEDE];
        let slack: f64 = ends.iter().map(|&kind| error[0][kind]).sum::<f64>()
            + f64::EPSILON * (nodes + 1) as f64;
        let conserved = (1..=nodes).all(|node| {
            let mass: f64 = ends
                .iter()
                .map(|&kind| solved[node * CAL_KINDS + kind])
                .sum();
            mass <= 1.0 + slack && mass >= -slack
        });
        if !conserved {
            for kind in ends {
                unresolved += 1;
                error[0][kind] = error[0][kind].max(
                    1.0 + (1..=nodes)
                        .map(|node| solved[node * CAL_KINDS + kind].abs())
                        .fold(0.0, f64::max),
                );
            }
        }
        for which in 0..2 {
            for kind in 0..CAL_KINDS {
                running[which][kind] = running[which][kind].max(error[which][kind]);
            }
        }
        for kind in [CAL_FILL, CAL_IMPROVE, CAL_RECEDE] {
            worst_defect = worst_defect.max(defect[kind]);
            worst_quadrature = worst_quadrature
                .max(quadrature[kind])
                .max(limit_quadrature[kind]);
        }
        worst_left_out = worst_left_out.max(share);
        if error.iter().flatten().any(|value| !value.is_finite()) {
            return Err("Unknown: the calendar tables have no finite error".into());
        }
        // F reads A through the events' times, as C reads it through their
        // price changes; the uncut law under the rows' mean times differs
        // from this one by at most the step's varied mass, carried through
        // the positions the same way (a probability is at most 1).
        let mut end_errors = [0.0; 2];
        for moment in 0..2 {
            limit_end_time_span[moment] =
                limit_end_time_span[moment].max(end_times[moment].abs());
            let omitted = match beyond_seconds {
                Some(seconds) => omitted_mass
                    .scale(limit_end_time_span[moment])?
                    .add(Interval::point(seconds))?
                    .add(mixture_tail_seconds)?
                    .upper,
                None => Interval::point(share).scale(whole_law[CAL_REST].abs())?.upper,
            };
            let rule_difference = Interval::point(end_times[moment])
                .sub(Interval::point(end_times_by_gauss[moment]))?;
            let residual = Interval::point(rule_difference.lower.abs().max(rule_difference.upper.abs()))
                .add(Interval::point(omitted))?;
            let cross = Interval::point(propagation_time).scale(running[1][TIMED[moment]])?;
            end_errors[moment] = propagate(residual, fill_running[moment], cross)?;
        }
        let fill_error = end_errors[0];
        for moment in 0..2 {
            fill_running[moment] = fill_running[moment].max(end_errors[moment]);
            fill_history[(x - 1) * timed + moment * (1 + m)] = end_times[moment];
        }
        fill_seconds[x - 1] = [end_times[0], end_errors[0]];
        recede_seconds[x - 1] = [end_times[1], end_errors[1]];
        for tables in fill_series.iter_mut().flatten() {
            for (table, &value) in tables.iter_mut().zip(&end_times) {
                table.push(value);
            }
        }
        // The whole law by first row: the limit's own equation, each row's
        // classes in place of the point's (the point's are their sum).
        for (point, of_rows) in point_rows.iter().enumerate() {
            let at = at_point(point);
            let (held, stays, t) = (
                &mixed[at * stride + limit * per_node..at * stride + (limit + 1) * per_node],
                kept[at],
                point_seconds[point],
            );
            let tails = &mixed_tails[at * m.max(1)..at * m.max(1) + m];
            let moments = &fill_mixed[at * timed..(at + 1) * timed];
            for (row, c) in of_rows {
                let mut part = [0.0_f64; CAL_KINDS + 1];
                classes.direct(c, tails, &mut part);
                let (leave, changed) = (c[SideClasses::LEAVE], c[SideClasses::LEAVE + 1]);
                for kind in 0..CAL_KINDS {
                    part[kind] += leave * (held[kind] + stays * whole_law[kind]);
                }
                part[CAL_MARK] += changed * (held[CAL_FILL] + stays * whole_law[CAL_FILL]);
                part[CAL_RECEDE_MARK] +=
                    changed * (held[CAL_RECEDE] + stays * whole_law[CAL_RECEDE]);
                let mut timed_reads: [f64; 2] = std::array::from_fn(|moment| {
                    leave * (moments[moment * (1 + m)] + stays * end_times[moment])
                });
                for at in 0..m {
                    let (serve, through_law) = (
                        &c[classes.serve(at)..classes.serve(at) + 3],
                        &held[CAL_KINDS * (1 + at)..CAL_KINDS * (2 + at)],
                    );
                    for kind in 0..CAL_KINDS {
                        part[kind] += serve[0] * through_law[kind];
                    }
                    part[CAL_MARK] += serve[1] * through_law[CAL_FILL];
                    part[CAL_RECEDE_MARK] += serve[1] * through_law[CAL_RECEDE];
                    for (moment, reads) in timed_reads.iter_mut().enumerate() {
                        *reads += serve[0] * moments[moment * (1 + m) + 1 + at];
                    }
                }
                let into = &mut by_row[((x - 1) * rows.len() + row) * BY_ROW
                    ..((x - 1) * rows.len() + row + 1) * BY_ROW];
                into[0] += part[CAL_FILL];
                into[1] += part[CAL_MARK];
                into[2] += timed_reads[0] + t * part[CAL_FILL];
                into[6] += timed_reads[1] + t * part[CAL_RECEDE];
                into[3] += part[CAL_REST];
                into[4] += part[CAL_RECEDE];
                into[5] += part[CAL_RECEDE_MARK];
            }
        }
        // The rows' parts are the limit's own equation split by first row:
        // they sum to the whole law but for the rounding of the sums. A
        // position where they do not has no law by row, and the tables are
        // not published with one.
        {
            let parts = &by_row[(x - 1) * rows.len() * BY_ROW..x * rows.len() * BY_ROW];
            let whole = [
                whole_law[CAL_FILL],
                whole_law[CAL_MARK],
                fill_time,
                whole_law[CAL_REST],
                whole_law[CAL_RECEDE],
                whole_law[CAL_RECEDE_MARK],
                end_times[1],
            ];
            for (field, &value) in whole.iter().enumerate() {
                // A price change's summands are at most the whole law's
                // |C|⁺ + |C^R|⁺ in all.
                let marks = if field == 1 || field == 5 {
                    whole_law[CAL_ABS_MARK].abs() + whole_law[CAL_ABS_RECEDE_MARK].abs()
                } else {
                    0.0
                };
                let (mut sum, mut size) = (0.0_f64, value.abs() + marks);
                for part in parts.chunks_exact(BY_ROW) {
                    sum += part[field];
                    size += part[field].abs();
                }
                if !((sum - value).abs()
                    <= f64::EPSILON * size * (points * (m + 2) + rows.len()) as f64)
                {
                    return Err(format!(
                        "Unknown: the calendar tables' whole law by row does not sum to the whole law at position {x} (entry {field}: {sum:e} against {value:e})"
                    ));
                }
            }
        }
        if !(fill_time.is_finite() && fill_error.is_finite()) {
            return Err("Unknown: the calendar tables are not finite".into());
        }
        // Held for the later positions' reads and for the readers.
        for node in 1..=limit {
            history[here + node * per_node..here + node * per_node + CAL_KINDS]
                .copy_from_slice(&solved[node * CAL_KINDS..(node + 1) * CAL_KINDS]);
            for (at, tables) in series.iter_mut().enumerate() {
                if keeps[at] {
                    for kind in 0..CAL_KINDS {
                        tables[(node - 1) * CAL_KINDS + kind].push(solved[node * CAL_KINDS + kind]);
                    }
                }
            }
        }
        values[(x - 1) * (nodes + 1) * CAL_KINDS..x * (nodes + 1) * CAL_KINDS]
            .copy_from_slice(&solved[CAL_KINDS..(nodes + 2) * CAL_KINDS]);
        errors[(x - 1) * 2 * CAL_KINDS..(x - 1) * 2 * CAL_KINDS + CAL_KINDS]
            .copy_from_slice(&error[0]);
        errors[(x - 1) * 2 * CAL_KINDS + CAL_KINDS..x * 2 * CAL_KINDS].copy_from_slice(&error[1]);
        reached = x;
        // In flight the fill within a time and its price changes fall to
        // zero with the position (the trades and removals a lot still needs
        // inside the window): past the position where A and |C|⁺ are below
        // binary64 of their largest values at every node, no later position
        // adds to a read, and the tables end there with zero beyond.
        if in_flight {
            let at = &solved[CAL_KINDS..(nodes + 1) * CAL_KINDS];
            let largest = |kind: usize| {
                at.chunks_exact(CAL_KINDS)
                    .map(|node| node[kind].abs())
                    .fold(0.0_f64, f64::max)
            };
            let (fill, mark) = (
                largest(CAL_FILL),
                largest(CAL_ABS_MARK).max(largest(CAL_MARK)),
            );
            flight_scale = [flight_scale[0].max(fill), flight_scale[1].max(mark)];
            if fill <= f64::EPSILON * flight_scale[0] && mark <= f64::EPSILON * flight_scale[1] {
                settled = true;
                break;
            }
        }
    }
    fill_seconds.truncate(reached);
    by_row.truncate(reached * rows.len() * BY_ROW);
    recede_seconds.truncate(reached);
    values.truncate(reached * (nodes + 1) * CAL_KINDS);
    errors.truncate(reached * 2 * CAL_KINDS);
    proved_errors.truncate(reached * 2 * CAL_KINDS);
    let first_event = match time.source {
        Some(law) => law.first_event_bounds(&classes, &seconds, work),
        None => Vec::new(),
    };
    Ok(CalendarTables {
        grid: grid.clone(),
        seconds,
        positions: reached,
        values,
        errors,
        proved_errors,
        first_event,
        defect: worst_defect,
        segment_defects,
        quadrature: worst_quadrature,
        left_out: worst_left_out,
        unresolved,
        in_flight,
        settled,
        keep_tails: Vec::new(),
        fill_seconds,
        recede_seconds,
        by_row,
        rows: rows.len(),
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
/// the change accrues on the review rows. The in-flight windows read
/// removal the same way, each row at its own conditional mean time; the
/// truncated law (`calendar_collocation`) takes the same mixture at every
/// point of the step's time law, on the same rows, quantity laws and
/// removal law (#407 K3).
///
/// For the reference's cycles (`absolute`) the windows carry |K^C|⁺ beside
/// K^C: the same expectation with every price change along the path taken
/// absolute (the class mark's |d + ḡe| by `abs_impacts`, |k|, the rows'
/// |change|). It is nondecreasing in the time, so it bounds how far K^C can
/// move between two times (`TruncationError`).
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
///   S_R(x)(1 − p₀) = E₀ R(x) + Σ_{r receding} π_r τ_r + Σ_c [e_c^end (1 − T_c)(x)
///                                  + e_c (p_c ∗ R)(x) + π_c (p_c ∗ S_R)(x)]
/// (e_c^end the time moment of the trades of c that move the touch: unfilled,
/// they end the order receding at their own time)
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
/// Truncated at a time (final design §7/§10: K3 gives the joint law at a
/// boundary v, not only the whole step). The lot's Keep law cut at v, A, D,
/// E^I, E^R, C, C^R and |C|⁺, |C^R|⁺ as functions of v, is not solved here:
/// it reads the step's time law itself, not its rows' mean times, and is
/// solved by `calendar_collocation` on the same row classes, quantity laws
/// and removal law, with the whole Keep law under that time law as its
/// limit v = ∞.
fn queue_continuation(
    rows: &[QueueEventRow],
    time: &StepTimeLaw<'_>,
    in_flight_seconds: f64,
    absolute: bool,
    pmfs: &[ServicePmf],
    impacts: &[ServicePmf],
    abs_impacts: &[ServicePmf],
    removal: &QueueContinuationRemoval,
    deadline: Option<std::time::Instant>,
    work: &mut dyn SolverWork,
) -> Result<QueueContinuationLaw> {
    super::performance::note(super::performance::Operation::QueueContinuation);
    if impacts.len() != pmfs.len() || abs_impacts.len() != pmfs.len() {
        return Err("queue continuation price marks do not match the service quantity laws".into());
    }
    if !(in_flight_seconds.is_finite() && in_flight_seconds >= 0.0) {
        return Err("invalid queue continuation in-flight bound".into());
    }
    removal.validate()?;
    work.charge(rows.len().saturating_mul(3))?;
    let resting_seconds: f64 = rows
        .iter()
        .map(|row| row.probability * row.elapsed_seconds)
        .sum();
    let mut windows = vec![0.0];
    if in_flight_seconds > 0.0 {
        windows.extend(
            ARRIVAL_BOUNDARIES_NS
                .iter()
                .map(|&ns| ns as f64 / 1e9)
                .filter(|&seconds| seconds < in_flight_seconds),
        );
        windows.push(in_flight_seconds);
    }
    let nodes = windows.len() - 1;
    let tables = WINDOWS + WINDOW_TABLES * nodes;
    work.charge(rows.len().saturating_mul(2 * nodes))?;
    // Linear interpolation between in-flight windows has no strict
    // continuous-window certificate.
    let mut sides = Vec::with_capacity(2);
    let mut work_parts = [0_usize; 2];
    // The sides are solved one after the other: each ends by `deadline` in
    // proportion to the positions it has to cover (a position costs the
    // same on either side), the ask by its share, the bid at `deadline`.
    let solve_started = std::time::Instant::now();
    let mut ended_by_budget = false;
    let limits = removal.position_limits.map(|limit| limit.max(1) as f64);
    let side_end = |side: i8| {
        deadline.map(|deadline| {
            let share = if side < 0 {
                limits[0] / (limits[0] + limits[1])
            } else {
                1.0
            };
            solve_started
                + deadline
                    .saturating_duration_since(solve_started)
                    .mul_f64(share)
        })
    };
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
        let mut channels: Vec<(usize, f64, f64)> = Vec::new();
        let mut ending: Vec<(usize, f64, f64)> = Vec::new();
        let mut idle_mark = 0.0;
        let (mut improve, mut recede, mut recede_mark) = (0.0, 0.0, 0.0);
        // Σ π τ over the rows that end the order receding past every
        // position a trade reaches (the receding changes and the trades
        // that move the touch), and over those that end it improving.
        let (mut receding_seconds, mut improving_seconds) = (0.0, 0.0);
        for row in rows {
            if let Some(receding) = shifts(row) {
                if receding {
                    recede += row.probability;
                    recede_mark += row.probability * row.price_change_ticks;
                    receding_seconds += row.probability * row.elapsed_seconds;
                } else {
                    improve += row.probability;
                    improving_seconds += row.probability * row.elapsed_seconds;
                }
            } else if let Some((measure, ends)) = serves(row) {
                if measure >= pmfs.len() {
                    return Err("queue service measure outside the market law".into());
                }
                if ends {
                    receding_seconds += row.probability * row.elapsed_seconds;
                }
                let list = if ends { &mut ending } else { &mut channels };
                let add = (row.probability, row.probability * row.carried_ticks);
                match list.iter_mut().find(|entry| entry.0 == measure) {
                    Some(entry) => {
                        entry.1 += add.0;
                        entry.2 += add.1;
                    }
                    None => list.push((measure, add.0, add.1)),
                }
            } else {
                idle_mark += row.probability * row.price_change_ticks;
            }
        }
        // A serving trade of no ordinary quantity (S = 0) leaves the lot
        // where it is: it counts with the rows that leave it, with its marks.
        let (mut empty, mut empty_mark) = (0.0, 0.0);
        for &(measure, mass, carried) in &channels {
            let zero = pmfs[measure].zero();
            empty += mass * zero;
            empty_mark += mass * impacts[measure].zero() + carried * zero;
        }
        let idle_mark = idle_mark + empty_mark;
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
        let passing_mark = idle_mark
            + channels
                .iter()
                .map(|&(measure, mass, carried)| {
                    mass * impacts[measure].tail(1) + carried * (1.0 - pmfs[measure].zero())
                })
                .sum::<f64>();
        let ending_mark: f64 = ending
            .iter()
            .map(|&(measure, mass, carried)| mass * impacts[measure].tail(0) + carried)
            .sum();
        let mut beyond = vec![0.0; tables];
        beyond[REST_SECONDS] = beyond_rest;
        beyond[RECEDE] = receded_limit;
        beyond[RECEDE_MARK] = (receded_limit * passing_mark + recede_mark + ending_mark) / terminal;
        // S_R(∞) ω = Σ_{receding ends} π τ + R(∞) Σ_{rows that go on} π τ:
        // an event that ends the order receding at its own time, or one
        // that goes on, its time added on the receding ends after it.
        beyond[RECEDE_SECONDS] = (receding_seconds
            + receded_limit * (resting_seconds - receding_seconds - improving_seconds))
            / terminal;
        let mut serving: Vec<usize> = channels
            .iter()
            .chain(&ending)
            .map(|entry| entry.0)
            .collect();
        serving.sort_unstable();
        serving.dedup();
        // A row's mass at one time into its group, by the row's class: an
        // own-side change, a serving trade (keeping the touch, or ending
        // the order), or a row that leaves the lot (a serving trade's S = 0
        // included). In flight (a Cancel sent) the order stays exposed
        // whatever the touch does: every serving trade serves it and a
        // receding change leaves it where it is.
        let serving_index = |measure: usize| {
            serving
                .iter()
                .position(|&entry| entry == measure)
                .ok_or_else(|| -> String { "queue continuation lost its serving measure".into() })
        };
        let classify = |group: &mut RowGroup,
                        row: &QueueEventRow,
                        weight: f64,
                        change: f64,
                        carried: f64,
                        in_flight: bool|
         -> Result<()> {
            group.mass += weight;
            match (shifts(row), serves(row)) {
                (Some(true), _) if !in_flight => {
                    group.recede += weight;
                    group.recede_mark += weight * change;
                }
                (Some(false), _) => group.improve += weight,
                (_, Some((measure, ends))) => {
                    let at = serving_index(measure)?;
                    let ends = ends && !in_flight;
                    let entry = if ends {
                        &mut group.ending[at]
                    } else {
                        &mut group.serve[at]
                    };
                    entry[0] += weight;
                    entry[1] += weight * carried;
                    entry[2] += weight * carried.abs();
                    if !ends {
                        // S = 0 leaves the lot where it is.
                        let zero = pmfs[measure].zero();
                        group.leave.0 += weight * zero;
                        group.leave.1 += weight * (impacts[measure].zero() + carried * zero);
                        group.leave.2 +=
                            weight * (abs_impacts[measure].zero() + carried.abs() * zero);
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
        let empty_group = |time: f64, split: [(usize, f64); 2]| RowGroup {
            time,
            time_index: 0,
            split,
            mass: 0.0,
            improve: 0.0,
            recede: 0.0,
            recede_mark: 0.0,
            leave: (0.0, 0.0, 0.0),
            serve: vec![[0.0; 3]; serving.len()],
            ending: vec![[0.0; 3]; serving.len()],
        };
        let add_group =
            |groups: &mut Vec<RowGroup>, time: f64, split: [(usize, f64); 2]| -> usize {
                match groups.iter().position(|group| group.time == time) {
                    Some(index) => index,
                    None => {
                        groups.push(empty_group(time, split));
                        groups.len() - 1
                    }
                }
            };
        // The whole Keep law W, C, F, D, R, C_R, S_R: the limit v = ∞ of the
        // lot's law under the step's own time law, the removal ahead at
        // every point of it (`calendar_collocation` on a grid without
        // nodes), with its parts by the step's first row.
        let limit_tables = calendar_collocation(
            side,
            false,
            rows,
            time,
            &CalendarGrid::limit_only(time.scale)?,
            pmfs,
            impacts,
            abs_impacts,
            removal,
            removal.position_limits[usize::from(side > 0)].max(1),
            side_end,
            work,
        )?;
        // In-flight windows: per window g, the rows inside it at their own
        // times, by the window their remaining time falls to. An improving
        // own-side change puts the order behind the touch, which a
        // same-price trade does not reach: it ends the exposure.
        let mut window_groups: Vec<Vec<RowGroup>> = Vec::with_capacity(nodes);
        for g in 1..=nodes {
            let mut groups = Vec::new();
            for row in rows.iter().filter(|row| {
                row.probability > 0.0
                    && (row.elapsed_seconds < windows[g] || row.elapsed_seconds == 0.0)
            }) {
                if shifts(row) == Some(false) {
                    continue;
                }
                let index = add_group(
                    &mut groups,
                    row.elapsed_seconds,
                    window_split(&windows, g, windows[g] - row.elapsed_seconds),
                );
                classify(
                    &mut groups[index],
                    row,
                    row.probability,
                    row.price_change_ticks,
                    row.carried_ticks,
                    true,
                )?;
            }
            let own: f64 = groups
                .iter()
                .map(|group| {
                    group
                        .split
                        .iter()
                        .filter(|(h, _)| *h == g)
                        .map(|(_, share)| share)
                        .sum::<f64>()
                        * group.leave.0
                })
                .sum();
            if !(own < 1.0) {
                return Err("Unknown: a queue in-flight window has no event that moves it".into());
            }
            window_groups.push(groups);
        }
        // Every group's time, sorted: removal reads the position at each of
        // them once per x.
        let mut times: Vec<f64> = window_groups
            .iter()
            .flatten()
            .map(|group| group.time)
            .collect();
        times.sort_by(f64::total_cmp);
        times.dedup();
        // Per time, the largest mass of a group read there: a mixture may
        // leave out ε over that mass on each side (`binomial_window`), so no
        // group's read moves by more than binary64 of its own sum.
        let mut time_mass = vec![0.0_f64; times.len()];
        for group in window_groups.iter_mut().flatten() {
            group.time_index = times.partition_point(|&time| time < group.time);
            time_mass[group.time_index] = time_mass[group.time_index].max(group.mass);
        }
        // The least share a family's equation keeps of itself (1 − its own
        // reads): the removal tails' error is carried through it.
        let mut least_own = 1.0_f64;
        // The serving measures the windows convolve.
        let window_served: Vec<bool> = (0..serving.len())
            .map(|at| {
                window_groups
                    .iter()
                    .flatten()
                    .any(|group| group.serve[at][0] != 0.0)
            })
            .collect();
        // One copy of every table per serving measure, carrying its ratio.
        let mut series: Vec<Vec<Series>> = serving
            .iter()
            .map(|&measure| {
                let ratio = pmfs[measure].ratio();
                beyond
                    .iter()
                    .map(|&value| Series::new(ratio, value))
                    .collect()
            })
            .collect();
        let side_index = usize::from(side > 0);
        let removal_rate = removal.per_lot_rates[side_index];
        let position_limit = removal.position_limits[side_index].max(1);
        // The reference cycles' tables run to their positions (the solve's
        // memory admitted for them, `calendar_solve_bytes`): allocated once.
        if absolute {
            for table in series.iter_mut().flatten() {
                table.reserve(usize::try_from(position_limit).unwrap_or(0));
            }
        }
        // Convolutions per measure and position: each window's 5 (3 without
        // its |K^C|⁺).
        let convolutions = if absolute { 5 } else { 3 } * nodes;
        // The reads themselves are charged per position once their removal
        // mixtures are known (each group reads every position of its own).
        let per_position = serving
            .iter()
            .map(|&measure| pmfs[measure].work())
            .sum::<usize>()
            .saturating_mul(convolutions)
            .saturating_add(tables);
        let per_read = 8 * serving.len() + 16;
        let (mut mark_scale, mut time_scale) = (0.0_f64, 0.0_f64);
        let mut values = vec![0.0; tables];
        // With removal a read reaches earlier positions: their convolutions
        // (windows 5, per measure).
        let mut window_history: Vec<Vec<Vec<[f64; 5]>>> = Vec::new();
        // Σ over the positions of the largest removal tail left out of a read.
        let mut removal_tails = 0.0_f64;
        let mut complete = true;
        // An in-flight window whose tables have fallen below precision: it
        // is zero from there on and holds no further position.
        let mut closed = vec![false; nodes + 1];
        // (T, I, |I|) of each serving measure at the current position.
        let mut tails = vec![[0.0_f64; 3]; serving.len()];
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
            let admitted = work
                .charge(per_position)
                .and_then(|()| {
                    reserve_solver_items::<f64>(work, series.len().saturating_mul(3 * tables))
                })
                .and_then(|()| {
                    if removal_rate > 0.0 {
                        reserve_solver_items::<f64>(
                            work,
                            serving.len().saturating_mul(convolutions),
                        )
                    } else {
                        Ok(())
                    }
                });
            match admitted {
                Ok(()) => {}
                Err(reason) if super::inventory::solver_resource_exhausted(&reason) => {
                    (complete, ended_by_budget) = (false, true);
                    break;
                }
                Err(reason) => return Err(reason),
            }
            x = x
                .checked_add(1)
                .ok_or("queue continuation position overflow")?;
            // The limit tables ended before this position (their time or the
            // solver's resources): the tables end with them.
            if x as usize > limit_tables.positions {
                x -= 1;
                (complete, ended_by_budget) = (false, true);
                break;
            }
            for (at, &measure) in serving.iter().enumerate() {
                tails[at] = [
                    pmfs[measure].tail(x),
                    impacts[measure].tail(x),
                    abs_impacts[measure].tail(x),
                ];
            }
            // Removal (see above): the n lots ahead thinned at the per-lot rate
            // r(n) = ωκL/(ωn + L − n), L = max(level, n), frozen at x
            // (`QueueRemovalLaw::ahead_rate`; n = max(x − Q̄, 0), zero at
            // x = 1): at an event t seconds later the lot is at x − K,
            // K ~ Binomial(n, 1 − e^{−rt}), read exactly over K but for a
            // tail below binary64 (`removal_mixture`).
            let ahead = (x - removal.own_lots).max(0);
            let per_lot = if ahead > 0 {
                removal.per_lot_rate(side_index, ahead)
            } else {
                0.0
            };
            let mut mixes: Vec<Vec<(i64, f64)>> = Vec::with_capacity(times.len());
            // Σ over the times of a group's mass times its mixture's tail: at
            // most what a family's reads leave out at this position.
            let mut largest_tail = 0.0_f64;
            let mut mixed = Ok(());
            for (&time, &mass) in times.iter().zip(&time_mass) {
                let tolerance = if mass > f64::EPSILON {
                    f64::EPSILON / mass
                } else {
                    1.0
                };
                match removal_mixture(
                    ahead.unsigned_abs(),
                    -(-per_lot * time).exp_m1(),
                    tolerance,
                    work,
                ) {
                    Ok((weights, tail)) => {
                        largest_tail += mass * tail;
                        mixes.push(
                            weights
                                .into_iter()
                                .map(|(removed, weight)| (x - removed as i64, weight))
                                .collect(),
                        );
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
            let reads: usize = window_groups
                .iter()
                .flatten()
                .map(|group| mixes.get(group.time_index).map_or(0, Vec::len))
                .sum();
            let admitted = mixed
                .and_then(|()| work.charge(reads.saturating_mul(per_read)))
                .and_then(|()| {
                    reserve_solver_items::<(i64, f64)>(work, mixes.iter().map(Vec::len).sum())
                });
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
            for (part, amount) in work_parts
                .iter_mut()
                .zip([per_position, reads.saturating_mul(per_read)])
            {
                *part = part.saturating_add(amount);
            }
            removal_tails += largest_tail;
            let held = |values: &[f64], table: usize, y: i64| -> Result<f64> {
                if y == x {
                    Ok(values[table])
                } else {
                    series
                        .first()
                        .map(|tables| tables[table].value(y))
                        .ok_or_else(|| "queue continuation lost its tables".into())
                }
            };
            let tails_at = |at: usize, measure: usize, y: i64| -> [f64; 3] {
                if y == x {
                    tails[at]
                } else {
                    [
                        pmfs[measure].tail(y),
                        impacts[measure].tail(y),
                        abs_impacts[measure].tail(y),
                    ]
                }
            };
            // The whole tables, read from the limit.
            let (whole, _) = limit_tables.whole(x)?;
            let fill = whole.fill.clamp(0.0, 1.0);
            values[FILL] = fill;
            values[MARK] = whole.mark;
            values[FILL_SECONDS] = whole.fill_seconds;
            values[REST_SECONDS] = whole.rest_seconds;
            values[RECEDE] = whole.recede.clamp(0.0, 1.0);
            values[RECEDE_MARK] = whole.recede_mark;
            values[RECEDE_SECONDS] = whole.recede_seconds;
            // The in-flight windows: K, K^C, |K^C|⁺ of each, from the
            // convolutions [K, I∗K, K^C, |I|∗K, |K^C|⁺].
            let mut convolved_window = vec![vec![[0.0_f64; 5]; nodes + 1]; serving.len()];
            for (at, &measure) in serving.iter().enumerate() {
                if !window_served[at] {
                    continue;
                }
                let (pmf, impact, abs_impact, held) = (
                    &pmfs[measure],
                    &impacts[measure],
                    &abs_impacts[measure],
                    &series[at],
                );
                for h in 1..=nodes {
                    let table = |kind: usize| &held[WINDOWS + WINDOW_TABLES * (h - 1) + kind];
                    convolved_window[at][h] = [
                        pmf.convolve(table(0), x, x - 1)?,
                        impact.convolve(table(0), x, x - 1)?,
                        pmf.convolve(table(1), x, x - 1)?,
                        0.0,
                        0.0,
                    ];
                    if absolute {
                        convolved_window[at][h][3] = abs_impact.convolve(table(0), x, x - 1)?;
                        convolved_window[at][h][4] = pmf.convolve(table(2), x, x - 1)?;
                    }
                }
            }
            let window_at = |at: usize, h: usize, y: i64| -> [f64; 5] {
                if y == x {
                    convolved_window[at][h]
                } else {
                    window_history[(y - 1) as usize][at][h]
                }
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
                            let (mass, carried, carried_abs) =
                                (weight * served, weight * carried, weight * carried_abs);
                            sum[0] += mass * tail;
                            sum[1] += mass * tail_mark + carried * tail;
                            sum[2] += mass * tail_abs + carried_abs * tail;
                            for (h, share) in group.split {
                                if h == 0 || share == 0.0 {
                                    continue;
                                }
                                let c = window_at(at, h, y);
                                let (mass, carried, carried_abs) =
                                    (share * mass, share * carried, share * carried_abs);
                                sum[0] += mass * c[0];
                                sum[1] += mass * (c[1] + c[2]) + carried * c[0];
                                sum[2] += mass * (c[3] + c[4]) + carried_abs * c[0];
                            }
                        }
                        for (h, share) in group.split {
                            let (mass, change, change_abs) = (
                                weight * share * group.leave.0,
                                weight * share * group.leave.1,
                                weight * share * group.leave.2,
                            );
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
                            let (k, k_mark, k_abs) = (
                                held(&values, table(0), y)?,
                                held(&values, table(1), y)?,
                                held(&values, table(2), y)?,
                            );
                            sum[0] += mass * k;
                            sum[1] += mass * k_mark + change * k;
                            sum[2] += mass * k_abs + change_abs * k;
                        }
                    }
                }
                let own = 1.0 - own_mass;
                if !(own > 0.0) {
                    return Err(
                        "Unknown: a queue in-flight window has no event that moves it".into(),
                    );
                }
                least_own = least_own.min(own);
                let within = (sum[0] / own).clamp(0.0, 1.0);
                values[index(0)] = within;
                values[index(1)] = (sum[1] + own_change * within) / own;
                values[index(2)] = if absolute {
                    (sum[2] + own_abs * within) / own
                } else {
                    0.0
                };
            }
            // Removal reads the convolutions of earlier positions.
            if removal_rate > 0.0 {
                window_history.push(convolved_window);
            }
            if values.iter().any(|value| !value.is_finite()) {
                return Err("Unknown: queue continuation is not finite".into());
            }
            for tables in &mut series {
                for (index, (table, &value)) in tables.iter_mut().zip(&values).enumerate() {
                    let open = if index < WINDOWS {
                        true
                    } else {
                        !closed[(index - WINDOWS) / WINDOW_TABLES + 1]
                            && (absolute || (index - WINDOWS) % WINDOW_TABLES != 2)
                    };
                    if open {
                        table.push(value);
                    }
                }
            }
            // The kind of a window table (None: not one).
            let window_kind =
                |table: usize| (table >= WINDOWS).then(|| (table - WINDOWS) % WINDOW_TABLES);
            let is_mark = |table: usize| match window_kind(table) {
                Some(kind) => kind != 0,
                None => [MARK, RECEDE_MARK].contains(&table),
            };
            mark_scale = (0..tables)
                .filter(|&table| is_mark(table))
                .map(|table| (values[table] - beyond[table]).abs())
                .fold(mark_scale, f64::max);
            time_scale = time_scale.max(values[FILL_SECONDS]);
            if fill > 0.0 {
            }
            // A window's K is settled when all it can still add, at most its
            // value times the equation's own amplification (1 − p₀)/ω (the
            // geometric bound of its tail), is below the rounding of its own
            // sum, ε·Σ: past that no read of the table can change.
            let totals: Option<&Vec<Series>> = series.first();
            let settled_probability = |table: usize| {
                totals.is_none_or(|tables| {
                    values[table] * amplification <= f64::EPSILON * tables[table].total()
                })
            };
            if serving.is_empty() {
                break;
            }
            for g in 1..=nodes {
                let first = WINDOWS + WINDOW_TABLES * (g - 1);
                closed[g] = closed[g]
                    || (settled_probability(first)
                        && (first + 1..first + WINDOW_TABLES).all(|table| {
                            values[table].abs() * amplification <= f64::EPSILON * mark_scale
                        }));
            }
            // The tables end where the published law has to reach (the limit
            // tables are solved to there), or where the solver budget does:
            // past that they have no value (incomplete), not a failed
            // publication.
            if x >= position_limit || work.remaining() < per_position.saturating_mul(2) {
                complete = false;
                break;
            }
            // The stopping rule is reachable only while a bin sum resolves
            // finer than what it waits for (`Series::resolution`): a
            // rounding r of the bin sums holds a table at about
            // r (1 − p₀)/ω. Past that the deeper positions are not resolved:
            // only an order that needs one lacks its continuation.
            let unresolved = series.first().is_some_and(|tables| {
                (0..tables.len()).any(|table| {
                    let waits_for = match (table, window_kind(table)) {
                        (REST_SECONDS | RECEDE | RECEDE_MARK | RECEDE_SECONDS, None) => {
                            return false;
                        }
                        (FILL_SECONDS, None) => f64::EPSILON * time_scale,
                        (FILL, None) | (_, Some(0)) => f64::EPSILON * tables[table].total(),
                        _ => f64::EPSILON * mark_scale,
                    };
                    waits_for > 0.0 && !(tables[table].resolution() * amplification < waits_for)
                })
            });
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
        // Σ_x tail(x)·S/least_own over the positions (`removal_bound`).
        // The bin sums of each measure's tables, admitted as memory and work
        // after the tables; without them a read convolves the tables.
        let reads = serving
            .iter()
            .zip(&series)
            .filter_map(|(&measure, tables)| {
                Some((
                    measure,
                    BinReads::new(tables, &pmfs[measure], nodes, positions, work)?,
                ))
            })
            .collect();
        sides.push(QueueContinuation {
            reads,
            channels: serving.into_iter().zip(series).collect(),
            positions,
            complete,
            beyond,
            ends: [improve, recede + ended],
            window_nodes: nodes,
            removal_bound: removal_tails / least_own,
            calendar: None,
            limit: Some(limit_tables),
        });
    }
    let [ask, bid]: [QueueContinuation; 2] = sides
        .try_into()
        .map_err(|_| "queue continuation lost a side")?;
    Ok(QueueContinuationLaw {
        sides: [ask, bid].map(std::sync::Arc::new),
        windows,
        ended_by_budget,
        calendar: vec![0.0],
        work_parts,
    })
}

/// The law of K ~ Binomial(n, p), the lots ahead removed before an event
/// (`queue_continuation`): (k, P(K = k)) over the k that hold all of it but
/// the returned tail, at most `tolerance` on each side, and the steps it
/// took. From the mode outward by the pmf's ratios; on each side the ratio
/// falls monotonically, so once P(k)·r/(1 − r) is below the tolerance, with
/// r the next ratio, it bounds all the mass left beyond k. The tail also holds
/// an empirical allowance for the point arithmetic and the kept mass's
/// distance from one. The window selection uses this estimate, while
/// `binomial_window_error` can enclose the discrepancy independently.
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
    let steps = usize::try_from(short)
        .unwrap_or(usize::MAX)
        .saturating_add(weights.len());
    let rounding = steps as f64 * f64::EPSILON * peak;
    (weights, tail + rounding + (1.0 - held).abs(), steps)
}

/// L1 discrepancy of the retained point window from the frozen removal
/// law at a single time, including omitted mass. Relative binomial weights
/// start at one at the center, so neither a log factorial nor a rounded
/// absolute seed is needed. The two tails have decreasing successive ratios.
fn binomial_window_error(
    n: u64,
    exposure: Interval,
    window: &[(u64, f64)],
    work: &mut dyn SolverWork,
) -> Result<f64> {
    let zero = Interval::point(0.0);
    let one = Interval::point(1.0);
    let keep = zero.sub(exposure.max(zero))?.exp()?.probability()?;
    let remove = one.sub(keep)?.probability()?;
    work.charge(window.len().saturating_mul(8).saturating_add(256))?;
    reserve_solver_items::<(Interval, f64)>(work, window.len())?;
    let Some((&(center, center_weight), rest)) = window.split_first() else {
        return Err("empty binomial window".into());
    };
    let mut terms = Vec::with_capacity(window.len());
    terms.push((one, center_weight));
    let mut tail = zero;
    for increasing in [true, false] {
        let ratio = |k: u64| -> Result<Interval> {
            let (numerator, denominator, gain, loss) = if increasing {
                (n - k, k + 1, remove, keep)
            } else {
                (k, n - k + 1, keep, remove)
            };
            Interval::from_integer(i128::from(numerator))
                .mul(gain)?
                .div_positive(Interval::from_integer(i128::from(denominator)).mul(loss)?)
                .map(|ratio| ratio.max(zero))
        };
        let mut k = center;
        let mut relative = one;
        for &(position, weight) in rest.iter().filter(|&&(position, _)| {
            if increasing { position > center } else { position < center }
        }) {
            relative = relative.mul(ratio(k)?)?.max(zero);
            k = position;
            terms.push((relative, weight));
        }
        if (increasing && k < n) || (!increasing && k > 0) {
            let next_ratio = Interval::point(ratio(k)?.upper);
            let bound = relative.mul(next_ratio)?.div_positive(one.sub(next_ratio)?)?;
            tail = tail.add(Interval::new(0.0, bound.upper)?)?;
        }
    }
    let held = Interval::sum(terms.iter().map(|&(relative, _)| relative))?;
    let total = held.add(tail)?;
    let mut error = tail.div_positive(total)?;
    for (relative, point) in terms {
        let difference = relative.div_positive(total)?.sub(Interval::point(point))?;
        error = error.add(Interval::point(difference.lower.abs().max(difference.upper.abs())))?;
    }
    Ok(error.upper)
}

/// `binomial_window`, charged to `work`.
fn removal_mixture(
    n: u64,
    p: f64,
    tolerance: f64,
    work: &mut dyn SolverWork,
) -> Result<(Vec<(u64, f64)>, f64)> {
    let short = n.min(n.saturating_sub(((n + 1) as f64 * p.clamp(0.0, 1.0)).floor() as u64));
    work.charge(
        usize::try_from(short)
            .unwrap_or(usize::MAX)
            .saturating_add(1),
    )?;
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
        let (mut below, mut below_lots) = (
            Vec::with_capacity(atoms.len() + 1),
            Vec::with_capacity(atoms.len() + 1),
        );
        let (mut sum, mut weighted) = (0.0, 0.0);
        below.push(0.0);
        below_lots.push(0.0);
        for &(lots, mass) in atoms {
            sum += mass;
            weighted += mass * lots as f64;
            below.push(sum);
            below_lots.push(weighted);
        }
        Self {
            lots: atoms.iter().map(|atom| atom.0).collect(),
            mass: atoms.iter().map(|atom| atom.1).collect(),
            below,
            below_lots,
        }
    }

    pub(super) fn atoms(&self) -> impl Iterator<Item = (i64, f64)> + '_ {
        self.lots.iter().copied().zip(self.mass.iter().copied())
    }

    pub(super) fn len(&self) -> usize {
        self.lots.len()
    }

    pub(super) fn point_ahead(&self) -> Option<i64> {
        match (self.lots.as_slice(), self.mass.as_slice()) {
            ([ahead], [1.0]) => Some(*ahead),
            _ => None,
        }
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ServicePmf {
    /// The measure of S = 0.
    zero: f64,
    /// (lower, upper, mass of each lot) of each bin.
    bins: Vec<(i64, i64, f64)>,
    /// (start, mass at start, ratio) of the geometric tail.
    tail: Option<(i64, f64, f64)>,
}

impl ServicePmf {
    /// Lower endpoint of the ordinary service support. A tail probability
    /// rounded to one is insufficient evidence that an order must clear.
    pub(super) fn minimum_service(&self) -> Option<i64> {
        if self.zero > 0.0 {
            return Some(0);
        }
        self.bins
            .iter()
            .filter(|bin| bin.2 > 0.0)
            .map(|bin| bin.0)
            .chain(self.tail.filter(|tail| tail.1 > 0.0).map(|tail| tail.0))
            .min()
    }

    fn has_positive_weighted_support(&self, weight: impl Fn(i64) -> f64) -> bool {
        (self.zero > 0.0 && weight(0) > 0.0)
            || self.bins.iter().any(|&(lower, _, mass)| mass > 0.0 && weight(lower) > 0.0)
            || self.tail.is_some_and(|(start, mass, _)| mass > 0.0 && weight(start) > 0.0)
    }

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
            bins: self
                .bins
                .iter()
                .map(|&(lower, upper, mass)| (lower, upper, mass * weight(lower)))
                .collect(),
            tail: self
                .tail
                .map(|(start, mass, ratio)| (start, mass * weight(start), ratio)),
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
        marks: &crate::joint::hawkes::MarkLaw,
        classes: &[crate::joint::response::QuantityImpact],
        probabilities: &[f64],
    ) -> Option<Self> {
        if probabilities.len() != classes.len() {
            return None;
        }
        let mut law = Self {
            zero: 0.0,
            bins: Vec::new(),
            tail: None,
        };
        for (class, &mass) in classes.iter().zip(probabilities) {
            if class.lower_lots == 0 {
                law.zero = mass;
            } else if class.lower_lots == marks.tail_start && marks.tail_offset == 0 {
                let excess = (class.mean_lots - marks.tail_start as f64).max(0.0);
                let success = 1.0 / (1.0 + excess);
                law.tail = Some((marks.tail_start, mass * success, 1.0 - success));
            } else {
                let bin = marks
                    .bins
                    .iter()
                    .find(|bin| bin.offset == 0 && bin.lower == class.lower_lots)?;
                law.bins.push((
                    bin.lower,
                    bin.upper,
                    mass / (i128::from(bin.upper) - i128::from(bin.lower) + 1) as f64,
                ));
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
        (0..=lots as i64)
            .map(|k| {
                let mut total = self.zero * queue.up_to(-k).0;
                for &(lower, upper, mass) in &self.bins {
                    let (full, _) = queue.up_to(lower - k);
                    let (within, within_lots) = queue.up_to(upper - k);
                    let (base, base_lots) = queue.up_to(lower - k);
                    total += mass
                        * ((upper - lower + 1) as f64 * full
                            + (upper + 1 - k) as f64 * (within - base)
                            - (within_lots - base_lots));
                }
                if let Some((start, mass, ratio)) = self.tail {
                    let scale = mass / (1.0 - ratio);
                    total += scale * (queue.up_to(start - k - 1).0 + geometric_from(start - k));
                }
                total
            })
            .collect()
    }

    /// Total positive-quantity mass of the frozen uniform-bin and geometric measure.
    fn positive_mass_enclosure(&self) -> Result<Interval> {
        let mut mass = Interval::point(0.0);
        for &(lower, upper, weight) in &self.bins {
            let count = Interval::from_integer(i128::from(upper) - i128::from(lower) + 1);
            mass = mass.add(count.scale(weight)?)?;
        }
        if let Some((_, weight, ratio)) = self.tail {
            mass = mass.add(Interval::point(weight)
                .div_positive(Interval::point(1.0).sub(Interval::point(ratio))?)?)?;
        }
        Ok(mass.max(Interval::point(0.0)))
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

    fn tail_enclosure(&self, x: i64, work: &mut dyn SolverWork) -> Result<Interval> {
        work.charge(self.bins.len().saturating_add(1))?;
        let mut total = Interval::point(if x <= 0 { self.zero } else { 0.0 });
        for &(lower, upper, mass) in &self.bins {
            let first = x.max(lower);
            if first <= upper {
                let count = Interval::from_integer(i128::from(upper) - i128::from(first) + 1);
                total = total.add(count.scale(mass)?)?;
            }
        }
        if let Some((start, mass, ratio)) = self.tail {
            if !(ratio.is_finite() && 0.0 <= ratio && ratio < 1.0 && mass.is_finite()) {
                return Err("invalid geometric service tail for a strict price-moment enclosure".into());
            }
            let mut exponent = u64::try_from(x.saturating_sub(start).max(0))
                .map_err(|_| "geometric service tail exponent overflow")?;
            let mut factor = Interval::point(ratio);
            let mut power = Interval::point(1.0);
            while exponent != 0 {
                work.charge(1)?;
                if exponent & 1 == 1 {
                    power = power.mul(factor)?;
                }
                exponent >>= 1;
                if exponent != 0 {
                    factor = factor.square()?;
                }
            }
            let denominator = Interval::point(1.0).sub(Interval::point(ratio))?;
            total = total.add(Interval::point(mass).mul(power)?.div_positive(denominator)?)?;
        }
        Ok(total)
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
        Self {
            ratio,
            beyond,
            values: Vec::new(),
            prefix: vec![0.0],
            prefix_low: vec![0.0],
            geometric: vec![0.0],
        }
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
        self.geometric
            .push(self.ratio * self.geometric[last] + value);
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
        match usize::try_from(x - 1)
            .ok()
            .and_then(|index| self.values.get(index))
        {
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
            (
                self.prefix[held as usize],
                self.prefix_low[held as usize] + self.beyond * (y - held) as f64,
            )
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
            let constant = if self.ratio < 1.0 {
                (1.0 - decay) / (1.0 - self.ratio)
            } else {
                (y - held) as f64
            };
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RowSource {
    /// An aggregate-trade channel of the market law.
    Channel(usize),
    /// A touch shift of the bid (0) or the ask (1); its up and down rows
    /// share one time law.
    Shift(usize),
    /// Nothing by the deadline.
    Deadline,
    /// The conditional successor measure could not be materialized.
    Unresolved,
}

impl RowSource {
    fn of(row: &StepRow) -> Result<Self> {
        Ok(match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => Self::Channel(channel),
            (EventTag::AggregateTrade { .. }, None) => {
                return Err("aggregate trade row lacks its channel".into());
            }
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
    pub(super) fn standing(
        &self,
        life: super::fill::Life,
        row: usize,
    ) -> Result<super::fill::Standing> {
        use super::fill::{Life, Standing};
        let index = match life {
            Life::Resting => {
                return Ok(Standing {
                    live: 1.0,
                    pending: 0.0,
                    gone: 0.0,
                    rejection_pending: 0.0,
                });
            }
            Life::Posted => 0,
            Life::Cancelling => 1,
            Life::Amended => 2,
            Life::AmendInFlight => 3,
        };
        match &self.lives[index] {
            Ok(rows) => rows
                .get(row)
                .copied()
                .ok_or_else(|| "command node outside its review".into()),
            Err(reason) => Err(reason.clone()),
        }
    }
}

/// One public review row under the point conditional law, as the live
/// price × quantity scan reads it (#407 K7). Probabilities are normalized
/// over the review's positive-mass rows.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct LivePointRow {
    pub probability: f64,
    /// Strict integration enclosure of this row's probability, including
    /// the point estimate retained by the solver.
    pub probability_bounds: Interval,
    pub elapsed_seconds: f64,
    /// Conditional first-arrival time enclosure for this row.
    pub elapsed_seconds_bounds: Interval,
    /// Unconditional time-moment enclosure used to bound the step duration.
    pub time_moment_bounds: Interval,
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
    /// Enclosure of the carried component used by both fill price and
    /// inventory re-basing.
    pub carried_ticks_bounds: Interval,
    /// Ψ(L; h_{t+s−}) − Ψ(L; h̄) before applying the trade's memory jump.
    pub memory_offset_ticks: f64,
    /// Outward enclosure over the row's conditional event-time interval.
    pub memory_offset_ticks_bounds: Interval,
    pub bid_after_ticks: i64,
    pub ask_after_ticks: i64,
}

/// The time law of one step of a `QueueServiceLaw`, published with it so
/// that every table solved on the law (the calendar tables, the in-flight
/// windows) is a function of the law alone (#407 K3: one conditional time
/// law for the whole queue kernel): the survival of the step,
///   S(t) = e^{−Λ(t)} / normalization, Λ(t) = rate·t + Σ_k excitation_k (1 − e^{−β_k t})/β_k,
/// each row's hazard on its bucket [lower, upper) (`QueueTimeRow`; the
/// upper end is the row's `QueueEventRow::support_upper_seconds`), so its
/// first-arrival density there is hazard(t)·S(t), and the part of every
/// row's price change the memory carries,
///   carried(t) = carried_base + Σ_k carried_k e^{−γ_k t} (ticks, γ = `carried_decays`).
/// `rows` is by row of `QueueServiceLaw::events`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueTimeLaw {
    pub decays: Vec<f64>,
    pub rate: f64,
    pub excitation: Vec<f64>,
    pub normalization: f64,
    /// The end of the densities' support: the review horizon, seconds.
    pub horizon: f64,
    pub carried_decays: Vec<f64>,
    pub carried_base: f64,
    pub carried: Vec<f64>,
    /// Official Mark evidence identity used to form the representative
    /// memory and carried-price path.
    pub price_response_version_sha256: String,
    pub rows: Vec<QueueTimeRow>,
}

/// One row of a `QueueTimeLaw`: its bucket's lower end, its hazard
/// `baseline` + Σ_k `coefficients`_k e^{−β_k t} (1/s, before the survival),
/// its price at t, `change_ticks` + carried(t) with the part no quantity
/// sets `carried_ticks` + carried(t), and, for the row on which nothing
/// happens by the horizon, its mass `atom` there (zero otherwise).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueTimeRow {
    pub lower_seconds: f64,
    pub baseline: f64,
    pub coefficients: Vec<f64>,
    pub change_ticks: f64,
    pub carried_ticks: f64,
    pub atom: f64,
}

struct QueuePropagationRow {
    time: Interval,
    leave: Interval,
}

struct QueuePropagationSupport {
    rows: Vec<QueuePropagationRow>,
    service: Interval,
    change: Interval,
    seconds: Interval,
}

#[derive(Clone, Copy)]
struct QueuePropagationWeights {
    gap: f64,
    lower: f64,
    change: f64,
    seconds: f64,
}

fn calendar_propagation_weights(
    support: &QueuePropagationSupport,
    ahead: i64,
    per_lot: Interval,
    work: &mut dyn SolverWork,
) -> Result<QueuePropagationWeights> {
    let one = Interval::point(1.0);
    let zero = Interval::point(0.0);
    let rate = Interval::from_integer(i128::from(ahead)).mul(per_lot)?.max(zero);
    let mut same = zero;
    let mut lower = support.service;
    for row in &support.rows {
        work.charge(if rate.upper == 0.0 { 1 } else { 128 })?;
        let exposure = rate.mul(row.time)?.max(zero);
        let stay = zero.sub(exposure)?.exp()?.min(one);
        same = same.add(row.leave.mul(stay)?)?;
        lower = lower.add(row.leave.mul(one.sub(stay)?.max(zero))?)?;
    }
    Ok(QueuePropagationWeights {
        gap: one.sub(Interval::point(same.upper))?.lower,
        lower: lower.upper,
        change: support.change.upper,
        seconds: support.seconds.upper,
    })
}

impl QueueTimeLaw {
    /// Ψ(L; h̄) for the representative memory used to publish this law.
    /// The stored carried path is the change from that reference potential,
    /// so its constant term is −Ψ(L; h̄).
    pub fn representative_potential_ticks(&self) -> f64 {
        -self.carried_base
    }

    /// Enclose each continuing row on its time support, before removal.
    fn propagation_support(
        &self,
        classes: &SideClasses<'_>,
        end: f64,
        work: &mut dyn SolverWork,
    ) -> Result<QueuePropagationSupport> {
        let zero = Interval::point(0.0);
        reserve_solver_items::<QueuePropagationRow>(work, self.rows.len())?;
        let mut support = QueuePropagationSupport {
            rows: Vec::with_capacity(self.rows.len()),
            service: zero,
            change: zero,
            seconds: zero,
        };
        for (row, event) in self.rows.iter().zip(classes.rows) {
            work.charge(1)?;
            match classes.own_shift(event) {
                Some(true) => continue,
                Some(false) if !classes.in_flight => continue,
                _ => {}
            }
            let serving = event.trade.filter(|&(side, _)| side == -classes.side);
            if serving.is_some() && event.touch_changed && !classes.in_flight {
                continue;
            }
            let upper = event.support_upper_seconds;
            let (time, mass, seconds) = if row.atom > 0.0 {
                if upper > end {
                    continue;
                }
                let mass = Interval::point(row.atom);
                (Interval::point(upper), mass, mass.scale(upper)?)
            } else {
                let hi = upper.min(end);
                let lo = row.lower_seconds;
                if lo >= hi {
                    continue;
                }
                work.charge(self.decays.len().saturating_add(1).saturating_mul(128))?;
                let (mass, saved) = self.density_panel_mass_and_time_saved(row, lo, hi, hi)?;
                let time = Interval::new(lo, hi)?;
                let seconds = mass.scale(hi)?.sub(saved)?.min(mass.mul(time)?).max(zero);
                (time, mass, seconds)
            };
            let mark = if serving.is_some() { row.carried_ticks } else { row.change_ticks };
            let mut carried = Interval::point(mark).add(Interval::point(self.carried_base))?;
            for (&decay, &weight) in self.carried_decays.iter().zip(&self.carried) {
                work.charge(128)?;
                carried = carried.add(time.scale(-decay)?.exp()?.scale(weight)?)?;
            }
            let mark_abs = Interval::point(carried.lower.abs().max(carried.upper.abs()));
            let (stay, service, change) = if let Some((_, measure)) = serving {
                let pmf = &classes.pmfs[measure];
                let absolute = &classes.abs_impacts[measure];
                let stay = pmf.zero();
                work.charge(pmf.work().saturating_add(absolute.work()))?;
                let service = pmf.positive_mass_enclosure()?;
                let change = absolute.positive_mass_enclosure()?
                    .add(Interval::point(absolute.zero()))?
                    .add(mark_abs.mul(service.add(Interval::point(stay))?)?)?;
                (stay, service, change)
            } else {
                (1.0, zero, mark_abs)
            };
            support.rows.push(QueuePropagationRow { time, leave: mass.scale(stay)?.max(zero) });
            support.service = support.service.add(mass.mul(service)?)?;
            support.change = support.change.add(mass.mul(change)?)?;
            // The time-weighted read combines zero service (LEAVE) and
            // continuing positive service. Counting all positive service
            // also covers the paths that fill instead of reading onward.
            support.seconds = support.seconds.add(
                seconds.mul(Interval::point(stay).add(service)?)?,
            )?;
        }
        Ok(support)
    }

    /// Mass and raw time moment of rows omitted when calendar quadrature ends early.
    /// Intersect each continuous row with its own active support.
    fn omitted_calendar_mass_and_seconds(
        &self,
        events: &[QueueEventRow],
        end: f64,
        work: &mut dyn SolverWork,
    ) -> Result<(f64, f64)> {
        let mut mass_upper = Interval::point(0.0);
        let mut seconds_upper = Interval::point(0.0);
        for (row, event) in self.rows.iter().zip(events) {
            work.charge(1)?;
            if row.atom > 0.0 {
                if event.support_upper_seconds > end {
                    let mass = Interval::point(row.atom);
                    mass_upper = mass_upper.add(mass)?;
                    seconds_upper = seconds_upper.add(mass.scale(event.support_upper_seconds)?)?;
                }
                continue;
            }
            let lo = end.max(row.lower_seconds);
            let hi = event.support_upper_seconds.min(self.horizon);
            if lo < hi {
                work.charge(self.decays.len().saturating_add(1).saturating_mul(128))?;
                let (mass, time_saved) = self.density_panel_mass_and_time_saved(row, lo, hi, hi)?;
                let seconds = mass.scale(hi)?.sub(time_saved)?.max(Interval::point(0.0));
                mass_upper = mass_upper.add(mass)?;
                seconds_upper = seconds_upper.add(seconds)?;
            }
        }
        Ok((mass_upper.upper, seconds_upper.upper))
    }

    /// Interval quadrature over the actual density support. Endpoints of
    /// each row bucket clip the integration panels. The mass of an atom
    /// is booked once on (left,right], including zero on the first panel.
    fn first_event_bounds(
        &self,
        classes: &SideClasses<'_>,
        nodes: &[f64],
        work: &mut dyn SolverWork,
    ) -> Vec<FirstEventBound> {
        if reserve_solver_items::<FirstEventBound>(work, nodes.len()).is_err() {
            return Vec::new();
        }
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        let mut cdf = zero;
        let mut holding = zero;
        let mut improve = zero;
        let mut recede = zero;
        let mut holding_upper = zero;
        let mut bounds = Vec::with_capacity(nodes.len());
        let mut left = 0.0;
        for &right in nodes {
            if !(left <= right && right.is_finite()) {
                break;
            }
            let mut integrate = || -> Result<_> {
                let mut mass = zero;
                let mut first_time_saved = zero;
                let mut shift_time_saved = zero;
                let mut next_improve = improve;
                let mut next_recede = recede;
                for (row, event) in self.rows.iter().zip(classes.rows) {
                    work.charge(1)?;
                    let end = event.support_upper_seconds;
                    let (piece, time_saved) = if row.atom > 0.0 {
                        if (left < end || (bounds.is_empty() && end == 0.0)) && end <= right {
                            let piece = Interval::point(row.atom);
                            let after = Interval::point(right).sub(Interval::point(end))?.max(zero);
                            (piece, piece.mul(after)?.max(zero))
                        } else {
                            continue;
                        }
                    } else {
                        let lo = left.max(row.lower_seconds);
                        let hi = right.min(end).min(self.horizon);
                        if lo >= hi {
                            continue;
                        }
                        work.charge(self.decays.len().saturating_add(1).saturating_mul(128))?;
                        self.density_panel_mass_and_time_saved(row, lo, hi, right)?
                    };
                    mass = mass.add(piece)?;
                    first_time_saved = first_time_saved.add(time_saved)?;
                    match classes.own_shift(event) {
                        Some(true) => {
                            next_improve = next_improve.add(piece)?;
                            shift_time_saved = shift_time_saved.add(time_saved)?;
                        }
                        Some(false) if !classes.in_flight => {
                            next_recede = next_recede.add(piece)?;
                            shift_time_saved = shift_time_saved.add(time_saved)?;
                        }
                        _ => {}
                    }
                }
                let survival = one.sub(Interval::point(cdf.upper.min(1.0)))?.max(zero);
                let width = Interval::point(right).sub(Interval::point(left))?.max(zero);
                // For a stop inside the panel, remove exactly right - t
                // from the time that would otherwise accrue through right.
                let cdf = cdf.add(mass)?;
                let right_survival = one.sub(Interval::point(cdf.upper.min(1.0)))?.max(zero);
                let panel_lower = width.mul(survival)?.sub(first_time_saved)?
                    .lower.max(width.mul(right_survival)?.lower).max(0.0);
                let holding = holding.add(Interval::point(panel_lower))?;
                let ended = improve.add(recede)?.lower.clamp(0.0, 1.0);
                let still_working = one.sub(Interval::point(ended))?;
                let panel_upper = width.mul(still_working)?.sub(shift_time_saved)?.upper;
                let holding_upper = holding_upper.add(Interval::point(panel_upper))?;
                Ok((cdf, holding, next_improve, next_recede, holding_upper))
            };
            let Ok(next) = integrate() else { break };
            (cdf, holding, improve, recede, holding_upper) = next;
            bounds.push(FirstEventBound {
                cdf_upper: cdf.upper.min(1.0),
                improve_lower: improve.lower.max(0.0),
                recede_lower: recede.lower.max(0.0),
                truncated_seconds_lower: holding.lower.max(0.0),
                truncated_seconds_upper: holding_upper.upper.min(right),
            });
            left = right;
        }
        bounds
    }

    /// Enclose both first-arrival mass and the integral of (right - t)
    /// against that mass. The rectangle also covers clipped hazards.
    fn density_panel_mass_and_time_saved(
        &self,
        row: &QueueTimeRow,
        lo: f64,
        hi: f64,
        right: f64,
    ) -> Result<(Interval, Interval)> {
        density_panel_mass_and_time_saved(
            self.rate,
            &self.excitation,
            &self.decays,
            self.normalization,
            row,
            lo,
            hi,
            right,
        )
    }

    fn validate(&self, events: &[QueueEventRow]) -> Result<()> {
        let finite = |values: &[f64]| values.iter().all(|value| value.is_finite());
        if self.rows.len() != events.len()
            || self.excitation.len() != self.decays.len()
            || self.carried.len() != self.carried_decays.len()
            || !finite(&self.decays)
            || !finite(&self.excitation)
            || !finite(&self.carried_decays)
            || !finite(&self.carried)
            || self
                .decays
                .iter()
                .chain(&self.carried_decays)
                .any(|decay| !(*decay > 0.0))
            || !(self.rate.is_finite() && self.rate >= 0.0)
            || !(self.normalization.is_finite() && self.normalization > 0.0)
            || !(self.horizon.is_finite() && self.horizon > 0.0)
            || !self.carried_base.is_finite()
            || !super::model::is_sha256(&self.price_response_version_sha256)
            || self.rows.iter().zip(events).any(|(row, event)| {
                row.coefficients.len() != self.decays.len()
                    || !finite(&row.coefficients)
                    || !(row.baseline.is_finite() && row.baseline >= 0.0)
                    || !(row.lower_seconds >= 0.0
                        && row.lower_seconds <= event.support_upper_seconds
                        && event.support_upper_seconds <= self.horizon)
                    || !row.change_ticks.is_finite()
                    || !row.carried_ticks.is_finite()
                    || !(row.atom.is_finite() && row.atom >= 0.0)
            })
        {
            return Err("invalid queue time law".into());
        }
        Ok(())
    }

    /// The law as the collocation reads it (`StepTimeLaw`), handed to `run`.
    fn with<R>(
        &self,
        events: &[QueueEventRow],
        scale: f64,
        run: impl FnOnce(&StepTimeLaw<'_>) -> Result<R>,
    ) -> Result<R> {
        self.validate(events)?;
        let survival = |seconds: f64| -> f64 {
            let excited: f64 = self
                .decays
                .iter()
                .zip(&self.excitation)
                .map(|(&decay, &total)| total * (-(-decay * seconds).exp_m1()) / decay)
                .sum();
            (-(self.rate * seconds + excited)).exp() / self.normalization
        };
        let carried = |seconds: f64| -> f64 {
            self.carried_base
                + self
                    .carried_decays
                    .iter()
                    .zip(&self.carried)
                    .map(|(&decay, &held)| held * (-decay * seconds).exp())
                    .sum::<f64>()
        };
        let density = |seconds: f64, out: &mut Vec<CalendarPiece>| -> Result<()> {
            let (alive, moved) = (survival(seconds), carried(seconds));
            for (index, (row, event)) in self.rows.iter().zip(events).enumerate() {
                if row.atom > 0.0
                    || !(row.lower_seconds <= seconds && seconds < event.support_upper_seconds)
                {
                    continue;
                }
                let rate = row.baseline
                    + row
                        .coefficients
                        .iter()
                        .zip(&self.decays)
                        .map(|(&coefficient, &decay)| coefficient * (-decay * seconds).exp())
                        .sum::<f64>();
                if rate > 0.0 {
                    out.push(CalendarPiece {
                        row: index,
                        mass: rate * alive,
                        seconds,
                        change_ticks: row.change_ticks + moved,
                        carried_ticks: row.carried_ticks + moved,
                    });
                }
            }
            Ok(())
        };
        let atoms = self
            .rows
            .iter()
            .zip(events)
            .enumerate()
            .filter(|(_, (row, _))| row.atom > 0.0)
            .map(|(index, (row, event))| {
                let (seconds, moved) = (
                    event.support_upper_seconds,
                    carried(event.support_upper_seconds),
                );
                CalendarPiece {
                    row: index,
                    mass: row.atom,
                    seconds,
                    change_ticks: row.change_ticks + moved,
                    carried_ticks: row.carried_ticks + moved,
                }
            })
            .collect();
        // |carried| ≤ |base| + Σ |carried_k|, and a row's change is its
        // carried part plus a constant of the row.
        let constant = self
            .rows
            .iter()
            .map(|row| row.change_ticks.abs().max(row.carried_ticks.abs()))
            .fold(0.0, f64::max);
        let change_bound = self.carried_base.abs()
            + self.carried.iter().map(|held| held.abs()).sum::<f64>()
            + constant;
        let rate_bound = (self.rate + self.excitation.iter().map(|total| total.abs()).sum::<f64>())
            / self.normalization;
        run(&StepTimeLaw {
            source: Some(self),
            scale,
            horizon: self.horizon,
            rate_bound,
            change_bound,
            survival: &survival,
            density: &density,
            atoms,
        })
    }
}

fn density_panel_mass_and_time_saved(
    rate: f64,
    excitation: &[f64],
    decays: &[f64],
    normalization: f64,
    row: &QueueTimeRow,
    lo: f64,
    hi: f64,
    right: f64,
) -> Result<(Interval, Interval)> {
    let zero = Interval::point(0.0);
    let one = Interval::point(1.0);
    let times = Interval::new(lo, hi)?;
    let width = Interval::point(hi).sub(Interval::point(lo))?;
    let evaluate = |times: Interval| -> Result<_> {
        let mut hazard = Interval::point(row.baseline);
        let mut first = zero;
        let mut second = zero;
        let mut cumulative = times.scale(rate)?;
        let mut total = Interval::point(rate);
        let mut total_first = zero;
        for ((&decay, &total_excitation), &row_coefficient) in
            decays.iter().zip(excitation).zip(&row.coefficients)
        {
            let memory = times.scale(-decay)?.exp()?;
            let term = memory.scale(row_coefficient)?;
            let derivative = term.scale(-decay)?;
            hazard = hazard.add(term)?;
            first = first.add(derivative)?;
            second = second.add(derivative.scale(-decay)?)?;
            cumulative = cumulative.add(
                one.sub(memory)?
                    .div_positive(Interval::point(decay))?
                    .scale(total_excitation)?,
            )?;
            let excited = memory.scale(total_excitation)?;
            total = total.add(excited)?;
            total_first = total_first.add(excited.scale(-decay)?)?;
        }
        let survival = cumulative
            .scale(-1.0)?
            .exp()?
            .div_positive(Interval::point(normalization))?;
        Ok((hazard, survival, first, second, total, total_first))
    };
    let (hazard, survival, first, second, total, total_first) = evaluate(times)?;
    let duration = Interval::point(right).sub(times)?.max(zero);
    let rectangle = hazard.max(zero).mul(survival)?.mul(width)?.max(zero);
    let time_rectangle = rectangle.mul(duration)?.max(zero);
    if hazard.lower < 0.0 {
        return Ok((rectangle, time_rectangle));
    }
    let curvature = second
        .sub(first.mul(total)?.scale(2.0)?)?
        .add(hazard.mul(total.square()?.sub(total_first)?)?)?
        .mul(survival)?;
    let midpoint = Interval::point(lo).add(Interval::point(hi))?.scale(0.5)?;
    let (middle_hazard, middle_survival, ..) = evaluate(midpoint)?;
    let midpoint_mass = middle_hazard.mul(middle_survival)?.mul(width)?;
    let midpoint_duration = Interval::point(right).sub(midpoint)?.max(zero);
    let remainder_factor = width
        .square()?
        .mul(width)?
        .div_positive(Interval::point(24.0))?;
    let enclose = |rectangle: Interval, midpoint: Interval, curvature: Interval| {
        let magnitude = curvature.lower.abs().max(curvature.upper.abs());
        let remainder = remainder_factor.scale(magnitude)?.upper;
        let integral = midpoint.add(Interval::new(-remainder, remainder)?)?;
        Interval::new(rectangle.lower.max(integral.lower), rectangle.upper.min(integral.upper))
    };
    // ((right - t) f)'' = (right - t) f'' - 2 f'.
    let density_first = first.sub(hazard.mul(total)?)?.mul(survival)?;
    let time_curvature = duration.mul(curvature)?.sub(density_first.scale(2.0)?)?;
    Ok((
        enclose(rectangle, midpoint_mass, curvature)?,
        enclose(time_rectangle, midpoint_mass.mul(midpoint_duration)?, time_curvature)?,
    ))
}

impl FirstReviewTimeLaw {
    fn mass_and_time_saved(
        &self,
        row: &FirstReviewMeasure,
        step: f64,
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, Interval)> {
        if !(self.rate.is_finite()
            && self.rate >= 0.0
            && self.normalization.is_finite()
            && self.normalization > 0.0
            && self.decays.len() == self.excitation.len()
            && self.decays.iter().all(|decay| decay.is_finite() && *decay > 0.0)
            && self.excitation.iter().all(|coefficient| coefficient.is_finite())
            && row.time_row.coefficients.len() == self.decays.len()
            && row.time_row.coefficients.iter().all(|coefficient| coefficient.is_finite())
            && row.time_row.baseline.is_finite()
            && row.time_row.baseline >= 0.0
            && row.time_row.lower_seconds.is_finite()
            && row.support_upper_seconds.is_finite()
            && row.time_row.lower_seconds <= row.support_upper_seconds
            && row.probability.is_finite()
            && row.probability > 0.0
            && row.probability <= 1.0
            && row.time_row.atom.is_finite()
            && row.time_row.atom >= 0.0
            && row.time_row.atom <= row.probability
            && (row.time_row.atom > 0.0
                || row.support_upper_seconds > row.time_row.lower_seconds))
        {
            return Err("invalid allocation-conditioned first-review time law".into());
        }
        let zero = Interval::point(0.0);
        let mut mass = zero;
        let mut time_saved = zero;
        let lo = row.time_row.lower_seconds.max(0.0);
        let hi = row.support_upper_seconds.min(step);
        if lo < hi {
            work.charge(self.decays.len().saturating_add(1).saturating_mul(128))?;
            (mass, time_saved) = density_panel_mass_and_time_saved(
                self.rate,
                &self.excitation,
                &self.decays,
                self.normalization,
                &row.time_row,
                lo,
                hi,
                step,
            )?;
        }
        let atom_time = row.support_upper_seconds;
        if row.time_row.atom > 0.0 && atom_time < step {
            let atom = Interval::point(row.time_row.atom.next_up());
            mass = mass.add(atom)?;
            time_saved = time_saved.add(
                Interval::point(step)
                    .sub(Interval::point(atom_time))?
                    .mul(atom)?,
            )?;
        }
        Ok((mass.max(zero), time_saved.max(zero)))
    }
}

/// The point queue service law of the published reference review (#407
/// K6): the law of one public event as a resting order meets it. The live
/// decision values every order remainder with the continuation solved on
/// it (`queue_continuation`), the queue value U of `select.rs`; the
/// reference values its quotes with the same continuation, so b, V and U
/// come from one kernel.
///
/// The continuation is a function of `events`, `time`, `in_flight_seconds`,
/// `removal` and the quantity laws of the market law
/// `market_parameters_sha256`, all published, so it is never serialized:
/// the reference solves it where it builds the law (the Learner thread)
/// and carries it in memory with the snapshot; a law read back from the WAL
/// or a checkpoint is solved again, deterministically, from the law itself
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
    /// The step's own time law, row for row of `events`: what the tables
    /// solved on this law read (`QueueTimeLaw`).
    pub time: QueueTimeLaw,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    marked_service: Option<QueueMarkedService>,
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

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct QueueMarkedService {
    service: Vec<ServicePmf>,
    impact: Vec<ServicePmf>,
    absolute_impact: Vec<ServicePmf>,
}

impl QueueMarkedService {
    fn covers(&self, events: &[QueueEventRow]) -> bool {
        let count = self.service.len();
        self.impact.len() == count
            && self.absolute_impact.len() == count
            && events.iter().all(|row| row.trade.is_none_or(|(_, mark)| mark < count))
            && [&self.service, &self.impact, &self.absolute_impact]
                .into_iter()
                .enumerate()
                .all(|(kind, measures)| measures.iter().all(|measure| {
                    let valid_mass = |mass: f64| mass.is_finite() && (kind == 1 || mass >= 0.0);
                    valid_mass(measure.zero)
                        && measure.bins.iter().all(|&(first, last, mass)| {
                            first > 0 && last >= first && valid_mass(mass)
                        })
                        && measure.tail.is_none_or(|(first, mass, ratio)| {
                            first > 0 && valid_mass(mass) && (0.0..1.0).contains(&ratio)
                        })
                }))
    }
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

    fn per_lot_rate_enclosure(&self, side_index: usize, ahead: i64) -> Result<Interval> {
        let level = self.level_lots[side_index].max(ahead);
        let rate = Interval::point(self.per_lot_rates[side_index]);
        if level == ahead {
            return Ok(rate);
        }
        let odds = Interval::point(self.ahead_odds);
        let position = Interval::from_integer(i128::from(ahead));
        let remaining = Interval::from_integer(i128::from(level) - i128::from(ahead));
        let denominator = odds.mul(position)?.add(remaining)?;
        rate.mul(odds)?
            .mul(Interval::from_integer(i128::from(level)))?
            .div_positive(denominator)
    }

    fn validate(&self) -> Result<()> {
        if self
            .per_lot_rates
            .iter()
            .any(|rate| !(rate.is_finite() && *rate >= 0.0))
            || !(self.ahead_odds.is_finite() && self.ahead_odds > 0.0)
            || self.level_lots.iter().any(|lots| *lots < 0)
            || self.own_lots < 1
            || self.position_limits.iter().any(|limit| *limit < 0)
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
pub struct SolvedContinuation(
    std::sync::Arc<
        std::sync::Mutex<(
            Option<std::sync::Arc<QueueContinuationLaw>>,
            [i64; 2],
            [i64; 2],
        )>,
    >,
);

impl SolvedContinuation {
    pub(super) fn get(&self) -> Option<std::sync::Arc<QueueContinuationLaw>> {
        self.0.lock().ok()?.0.clone()
    }

    /// The held table and deepest completed solve limits (ask, bid).
    fn state(&self) -> (Option<std::sync::Arc<QueueContinuationLaw>>, [i64; 2]) {
        self.0
            .lock()
            .map_or((None, [0, 0]), |held| (held.0.clone(), held.1))
    }

    /// Record that a reader needs the positions `need` (ask, bid): the
    /// deepest asked for stays, for the next solve off the reader's thread
    /// (`InventoryReview::queue_continuation_requested`).
    pub(super) fn request(&self, need: [i64; 2]) {
        if let Ok(mut held) = self.0.lock() {
            for side in 0..2 {
                held.2[side] = held.2[side].max(need[side]);
            }
        }
    }

    /// The deepest positions readers asked for (ask, bid); zero when none
    /// did.
    pub(super) fn requested(&self) -> [i64; 2] {
        self.0.lock().map_or([0, 0], |held| held.2)
    }

    /// A reader asked for positions the held table does not cover and no
    /// solve has yet completed at that limit. A completed partial result
    /// counts; a resource error before publication leaves the request pending.
    fn pending(&self) -> bool {
        self.0.lock().is_ok_and(|held| {
            (0..2).any(|side| {
                held.2[side] > held.1[side]
                    && !held
                        .0
                        .as_ref()
                        .is_some_and(|solved| solved.sides[side].covers(held.2[side]))
            })
        })
    }

    /// Position `position` of side `side` (0 the ask, 1 the bid) is neither
    /// covered nor reached by the limits of a completed solve.
    #[cfg(test)]
    fn owed(&self, side: usize, position: i64) -> bool {
        self.0.lock().is_ok_and(|held| {
            position > held.1[side]
                && !held
                    .0
                    .as_ref()
                    .is_some_and(|solved| solved.sides[side].covers(position))
        })
    }

    /// Take over what `source` holds: its table, the depths its solves
    /// completed at and the depths its readers asked for. Only between laws
    /// whose tables are the same function (`QueueServiceLaw::inherit_cover`).
    fn inherit(&self, source: &Self) {
        if std::sync::Arc::ptr_eq(&self.0, &source.0) {
            return;
        }
        let Ok((table, attempted, requested)) =
            source.0.lock().map(|held| (held.0.clone(), held.1, held.2))
        else {
            return;
        };
        if let Some(table) = table {
            self.install(table, attempted);
        }
        self.request(requested);
    }

    /// Each live side is solved independently on the same window grid.
    /// An exhausted solve can improve one side without replacing the other.
    fn install(
        &self,
        law: std::sync::Arc<QueueContinuationLaw>,
        limits: [i64; 2],
    ) -> std::sync::Arc<QueueContinuationLaw> {
        let Ok(mut held) = self.0.lock() else {
            return law;
        };
        let next = held.0.as_ref().map_or_else(
            || law.clone(),
            |current| {
                let replace = [0, 1].map(|side| {
                    let (new, old) = (&law.sides[side], &current.sides[side]);
                    let covers_old =
                        new.complete || (!old.complete && new.positions >= old.positions);
                    covers_old
                        && old.calendar.as_ref().is_none_or(|previous| {
                            new.calendar
                                .as_ref()
                                .is_some_and(|updated| updated.positions >= previous.positions)
                        })
                });
                match replace {
                    [true, true] => law.clone(),
                    [false, false] => current.clone(),
                    _ if law.calendar.len() == 1
                        && current.calendar.len() == 1
                        && law.windows == current.windows =>
                    {
                        std::sync::Arc::new(QueueContinuationLaw {
                            sides: std::array::from_fn(|side| {
                                if replace[side] {
                                    law.sides[side].clone()
                                } else {
                                    current.sides[side].clone()
                                }
                            }),
                            windows: law.windows.clone(),
                            ended_by_budget: law.ended_by_budget,
                            calendar: vec![0.0],
                            work_parts: law.work_parts,
                        })
                    }
                    _ => current.clone(),
                }
            },
        );
        let previous = held.0.replace(next.clone());
        for side in 0..2 {
            held.1[side] = held.1[side].max(limits[side]);
        }
        drop(held);
        drop(previous);
        next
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
            Some(law) => write!(
                formatter,
                "SolvedContinuation({}, {} positions, {} windows)",
                law.sides[0].positions,
                law.sides[1].positions,
                law.windows.len() - 1
            ),
            None => formatter.write_str("SolvedContinuation(absent)"),
        }
    }
}

/// The queue continuation of a resting order on each side
/// (`queue_continuation`): per queue position x = a + j of its lot j.
#[derive(Debug)]
pub struct QueueContinuationLaw {
    /// Index 0: an ask (served by buy aggressors); 1: a bid.
    pub(super) sides: [std::sync::Arc<QueueContinuation>; 2],
    /// The in-flight windows, seconds, increasing from 0 (no window).
    pub(super) windows: Vec<f64>,
    /// Whether a side ended where its time or the solver's resources did
    /// (its deeper positions are incomplete for that reason).
    pub ended_by_budget: bool,
    /// The calendar nodes, seconds, increasing from 0 (no node).
    pub(super) calendar: Vec<f64>,
    /// The work it charged, by part: the convolutions and tables of each
    /// position, and the uncut and window groups' reads over their removal
    /// mixtures (`queue_continuation`).
    pub work_parts: [usize; 2],
}

#[cfg(test)]
mod flight_deadline_tests {

    #[test]
    fn arrival_panel_enclosures_cover_constant_competing_hazards() {
        use super::PointHazards;
        let hazards = PointHazards {
            baseline: vec![0.25], coefficients: vec![vec![]], beta: vec![],
            total_baseline: 0.5, total_coefficients: vec![],
            shift: [0.25, 0.0], up_fraction: [0.0; 2],
        };
        let mut work = usize::MAX;
        for (a, b) in [(0.0_f64, 0.125_f64), (1.0, 1.5), (1.0, 1.0)] {
            let bounds = hazards.arrival_panel_enclosures(a, b, None, &mut work).unwrap();
            let mass = 0.5 * ((-0.5 * a).exp() - (-0.5 * b).exp());
            let moment = 0.5 * ((a + 2.0) * (-0.5 * a).exp() - (b + 2.0) * (-0.5 * b).exp());
            for &(probability, time, _) in &bounds[..2] {
                assert!(probability.contains(mass));
                assert!(time.contains(moment));
            }
            let zero = super::Interval::point(0.0);
            assert_eq!(bounds[2], (zero, zero, zero));
        }
    }

    #[test]
    fn competing_hazard_segment_preserves_mass_and_conditional_moments() {
        use super::{Interval, PointHazards, PointIntegral, PointIntegrals};
        let hazard = PointHazards {
            baseline: vec![0.25], coefficients: vec![vec![]], beta: vec![],
            total_baseline: 0.5, total_coefficients: vec![],
            shift: [0.25, 0.0], up_fraction: [0.0; 2],
        };
        let a = 2.0;
        let b = a + 1e-8;
        let mut work = usize::MAX;
        let actual = hazard.integrals(a, b, None, &mut work).unwrap();
        let mass = (-0.5_f64 * a).exp() * (-(-0.5 * (b - a)).exp_m1());
        assert_eq!(actual.channels[0].mass + actual.shifts[0].mass, mass);
        assert_eq!(actual.channels[0], actual.shifts[0]);

        let slow = PointHazards {
            beta: vec![f64::from_bits(1)], total_coefficients: vec![1.0],
            total_baseline: 0.0, ..hazard
        };
        assert_eq!(slow.compensator_increment(0.0, 0.25), 0.25);

        let mut mock = PointIntegrals {
            channels: vec![PointIntegral {
                mass: 0.5,
                time: 0.25,
                carry: -0.125,
                mass_bounds: Interval::new(0.49, 0.51).unwrap(),
                time_bounds: Interval::new(0.24, 0.26).unwrap(),
                carry_bounds: Interval::new(-0.13, -0.12).unwrap(),
            }],
            shifts: [PointIntegral {
                mass: 0.0,
                time: 0.0,
                carry: 0.0,
                mass_bounds: Interval::point(0.0),
                time_bounds: Interval::point(0.0),
                carry_bounds: Interval::point(0.0),
            }; 2],
            has_price: true,
            carry_support: Interval::new(-1.0, 1.0).unwrap(),
            omitted: 0.0,
        };
        mock.conserve_arrival_mass(0.25).unwrap();
        assert_eq!(mock.channels[0].mass, 0.25);
        assert_eq!(mock.channels[0].time, 0.125);
        assert_eq!(mock.channels[0].carry, -0.0625);
        assert_eq!(mock.omitted, 0.25);
    }

    #[test]
    fn live_arrival_normalization_preserves_the_no_arrival_atom() {
        use super::{InventoryReview, LivePointRow, RowSource};
        let row = |probability, at_deadline| LivePointRow {
            probability,
            probability_bounds: super::Interval::point(probability),
            at_deadline,
            elapsed_seconds: 1.0,
            elapsed_seconds_bounds: super::Interval::point(1.0),
            time_moment_bounds: super::Interval::point(probability),
            support_lower_seconds: 0.0, support_upper_seconds: 1.0,
            source: if at_deadline { RowSource::Deadline } else { RowSource::Channel(0) },
            aggressor: None, measure: None, touch_changed: false,
            price_change_ticks: 0.0, carried_ticks: 0.0, memory_offset_ticks: 0.0,
            carried_ticks_bounds: super::Interval::point(0.0),
            memory_offset_ticks_bounds: super::Interval::point(0.0),
            bid_after_ticks: 100, ask_after_ticks: 101,
        };
        let rows = InventoryReview::scale_live_arrivals(
            vec![row(0.125, false), row(0.375, false), row(0.75, true)],
            0.25,
        ).unwrap();
        assert_eq!(rows.iter().map(|row| row.probability).collect::<Vec<_>>(), [0.0625, 0.1875, 0.75]);
        assert!(InventoryReview::scale_live_arrivals(vec![row(0.75, true)], 0.25).is_err());
    }
}

/// One lot of a resting order as the published continuation holds it:
/// `fill` W, `mark` C (ticks), `fill_seconds` F, `rest_seconds` D, `recede`
/// R, `recede_mark` C_R and `recede_seconds` S_R of `queue_continuation`.
/// The lot rests until it fills or the order ends on an own-side change,
/// so D = F + S_R + S_I with S_I the time moment of the improving ends:
/// each kind of end has its own time moment, none shared out by masses.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ContinuationLot {
    pub fill: f64,
    pub mark: f64,
    pub fill_seconds: f64,
    pub rest_seconds: f64,
    pub recede: f64,
    pub recede_mark: f64,
    pub recede_seconds: f64,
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
    /// The in-flight windows held (`QueueContinuationLaw::windows` less the
    /// first, no window).
    window_nodes: usize,
    /// The error of a table read through the removal law's left-out tails,
    /// per unit of the table's magnitude (`queue_continuation`).
    pub(super) removal_bound: f64,
    /// The side's calendar tables (`calendar_collocation`), where the law
    /// carries a calendar (`QueueCalendar`).
    pub(super) calendar: Option<CalendarTables>,
    /// The whole Keep law these tables' W … S_R were read from (the limit
    /// alone, no node), with its parts by the step's first row
    /// (`CalendarTables::whole_by_row`).
    pub(super) limit: Option<CalendarTables>,
}

/// One lot's Keep law truncated at a time (`calendar_collocation`): A, C,
/// D, E^I, E^R, C^R, |C|⁺, |C^R|⁺ (or the most each errs by).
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

impl CalendarLot {
    fn of(kinds: &[f64; CAL_KINDS]) -> Self {
        Self {
            fill: kinds[CAL_FILL],
            mark: kinds[CAL_MARK],
            rest_seconds: kinds[CAL_REST],
            improve: kinds[CAL_IMPROVE],
            recede: kinds[CAL_RECEDE],
            recede_mark: kinds[CAL_RECEDE_MARK],
            abs_mark: kinds[CAL_ABS_MARK],
            abs_recede_mark: kinds[CAL_ABS_RECEDE_MARK],
        }
    }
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
        self.recede_seconds += weight * other.recede_seconds;
    }
}

/// The bin sums of a serving measure's tables that `ServicePmf::convolve`
/// reads at position x with last = x − 1 (`QueueContinuation::lot_after`):
/// for each read table and each bin [lower, upper]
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
        WINDOWS + 2 * nodes
    }

    /// The read slot of `table`, if it is read through a quantity law.
    fn slot(table: usize, nodes: usize) -> Option<usize> {
        if table < WINDOWS {
            return Some(table);
        }
        let window = table.checked_sub(WINDOWS)?;
        let (node, kind) = (window / WINDOW_TABLES, window % WINDOW_TABLES);
        (node < nodes && kind < 2).then_some(WINDOWS + 2 * node + kind)
    }

    /// The bin sums of `series` at x = 1..=`positions` for the bins of
    /// `pmf`; None when the work or memory is not admitted (the reads then
    /// convolve the tables directly).
    fn new(
        series: &[Series],
        pmf: &ServicePmf,
        nodes: usize,
        positions: usize,
        work: &mut dyn SolverWork,
    ) -> Option<Self> {
        let tables = Self::table_count(nodes);
        let width = pmf.bins.len() + 1;
        let count = positions.checked_mul(tables)?.checked_mul(width)?;
        if super::inventory::reserve_solver_items::<f64>(work, count).is_err()
            || work.charge(count).is_err()
        {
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
                    values.push(if last >= 1 && lower <= high {
                        f.range(x - high, x - lower)
                    } else {
                        0.0
                    });
                }
                values.push(match tail_start {
                    Some(start) if last >= 1 && start <= last => {
                        f.geometric_range(x - last, x - start)
                    }
                    _ => 0.0,
                });
            }
        }
        (values.len() == count).then(|| Self {
            bins: pmf
                .bins
                .iter()
                .map(|&(lower, upper, _)| (lower, upper))
                .collect(),
            tail_start,
            ratio: pmf.ratio(),
            positions,
            tables,
            values,
        })
    }

    /// Whether `pmf` has these bins, tail and ratio.
    fn serves(&self, pmf: &ServicePmf) -> bool {
        pmf.ratio() == self.ratio
            && pmf.tail.map(|(start, ..)| start) == self.tail_start
            && pmf.bins.len() == self.bins.len()
            && pmf
                .bins
                .iter()
                .zip(&self.bins)
                .all(|(&(lower, upper, _), &bin)| (lower, upper) == bin)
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
    fn convolve(
        &self,
        measure: usize,
        tables: &[Series],
        pmf: &ServicePmf,
        table: usize,
        x: i64,
    ) -> Result<f64> {
        let nodes = self.window_nodes;
        if let Some((_, reads)) = self.reads.iter().find(|(serving, _)| *serving == measure)
            && let Some(slot) = BinReads::slot(table, nodes)
            && x >= 1
            && x as usize <= reads.positions
            && reads.serves(pmf)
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

    /// The deepest position with a value, None when every position has one
    /// (the table is complete): a reader of a held table omits what lies
    /// past it (`InventoryReview::queue_continuation_held`).
    pub(super) fn covered_to(&self) -> Option<i64> {
        if self.complete {
            None
        } else {
            Some(self.positions as i64)
        }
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
            recede_seconds: self.value(RECEDE_SECONDS, x)?,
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

    fn tables(&self, measure: usize) -> Result<&[Series]> {
        self.channels
            .iter()
            .find(|(serving, _)| *serving == measure)
            .map(|(_, tables)| tables.as_slice())
            .ok_or_else(|| {
                "Unknown: the queue continuation lacks the service measure of this row".into()
            })
    }

    /// The lot at position x after an aggregate trade of measure `measure`
    /// that did not fill it: every table's expectation over the trade's
    /// quantity S < x, the lot left at x − S (at x for S = 0), with the
    /// trade's own price change by that quantity (the class mark of `impact`
    /// plus `carried`, ticks) carried into the later fill or receding end.
    pub(super) fn lot_after(
        &self,
        measure: usize,
        pmf: &ServicePmf,
        impact: &ServicePmf,
        carried: f64,
        x: i64,
    ) -> Result<ContinuationLot> {
        self.require(x)?;
        let tables = self.tables(measure)?;
        let after =
            |table: usize| -> Result<f64> {
                Ok(self.convolve(measure, tables, pmf, table, x)?
                    + pmf.zero() * tables[table].value(x))
            };
        let marked = |table: usize| -> Result<f64> {
            Ok(self.convolve(measure, tables, impact, table, x)?
                + impact.zero() * tables[table].value(x))
        };
        let (fill, recede) = (after(FILL)?, after(RECEDE)?);
        Ok(ContinuationLot {
            fill,
            mark: after(MARK)? + marked(FILL)? + carried * fill,
            fill_seconds: after(FILL_SECONDS)?,
            rest_seconds: after(REST_SECONDS)?,
            recede,
            recede_mark: after(RECEDE_MARK)? + marked(RECEDE)? + carried * recede,
            recede_seconds: after(RECEDE_SECONDS)?,
        })
    }

    /// Work of one `lot_after` with this quantity law.
    pub(super) fn work(pmf: &ServicePmf) -> usize {
        pmf.work().saturating_mul(10)
    }
}

impl QueueServiceLaw {
    /// The deepest queue positions (ask, bid) readers of the held table
    /// asked for (`InventoryReview::request_queue_cover`); [0, 0] when none
    /// did. A law built to replace this one takes them into its
    /// `position_limits`, so the request outlives the law it was made on
    /// (R3: merged background requests keep the cover still asked for).
    pub fn requested_positions(&self) -> [i64; 2] {
        self.continuation.requested()
    }

    /// The deepest position limits (ask, bid) a solve of this law's table
    /// completed at; [0, 0] before the first result. A solve may have ended at
    /// its budget short of them: what is held is `covered_positions`.
    pub fn attempted_positions(&self) -> [i64; 2] {
        self.continuation.state().1
    }

    /// The deepest position the held table has a value for on each side
    /// (ask, bid): None without a table, `i64::MAX` on a complete side
    /// (every position has a value).
    pub fn covered_positions(&self) -> Option<[i64; 2]> {
        self.continuation.get().map(|solved| {
            std::array::from_fn(|side| solved.sides[side].covered_to().unwrap_or(i64::MAX))
        })
    }

    /// The order at queue position `position` of side `side` (0 the ask,
    /// 1 the bid) is still owed a solve: the held table does not cover its
    /// position and no solve completed at a depth that reaches it.
    /// False once such a solve has completed, also one
    /// that ended at its budget short of the position (it is not tried
    /// again on this law, `InventoryReview::queue_continuation_requested`).
    #[cfg(test)]
    pub(crate) fn cover_owed(&self, side: usize, position: i64) -> bool {
        side < 2 && self.continuation.owed(side, position)
    }

    /// Whether the table solved on `source` is this law's table as well:
    /// the table is a function of `events`, `time`, `in_flight_seconds`,
    /// the removal law and the quantity laws of the market law, and
    /// `removal.position_limits` only says how deep a solve runs (position
    /// x is solved from the positions up to x, whatever the limit). So two
    /// laws equal in everything but `position_limits` agree bit for bit on
    /// every position both hold.
    pub fn same_table(&self, source: &QueueServiceLaw) -> bool {
        let limits = |law: &QueueServiceLaw| QueueContinuationRemoval {
            position_limits: [0, 0],
            ..law.removal
        };
        self.market_parameters_sha256 == source.market_parameters_sha256
            && self.in_flight_seconds.to_bits() == source.in_flight_seconds.to_bits()
            && limits(self) == limits(source)
            && self.events == source.events
            && self.time == source.time
            && self.marked_service == source.marked_service
    }

    /// Take over the cover of `source`, the law this one replaces. Under
    /// `same_table` its held table, the depths its solves completed at and
    /// the depths its readers asked for all become this law's, and true is
    /// returned. Otherwise (the usual case: a new review has new rows)
    /// nothing solved carries over and only the depths asked for are
    /// registered here, so the next `queue_continuation_requested` solves
    /// this law to them; false is returned. The calendar's tables are not
    /// inherited: they belong to a calendar grid, which is not serialized
    /// and not compared.
    pub fn inherit_cover(&self, source: &QueueServiceLaw) -> bool {
        if self.same_table(source) {
            self.continuation.inherit(&source.continuation);
            true
        } else {
            self.continuation.request(source.continuation.requested());
            false
        }
    }

    /// The longest supported event time in this review, with the scheduled
    /// review length as a floor.
    pub fn review_window_seconds(&self, review_seconds: f64) -> f64 {
        self.events
            .iter()
            .map(|row| row.support_upper_seconds)
            .fold(review_seconds, f64::max)
    }

    /// Whether `InventoryReview::queue_continuation_requested` would solve
    /// (`request_queue_cover` asked for positions that are not held and
    /// were not tried): the thread that owns the solves asks before it
    /// builds a review for one.
    pub(crate) fn cover_requested(&self) -> bool {
        self.continuation.pending()
    }

    /// The share of the positions to its limits the continuation held with
    /// the law solved (the smaller side's): 1 when complete or unsolved.
    pub fn solved_share(&self) -> f64 {
        self.continuation.state().0.map_or(1.0, |solved| {
            (0..2)
                .map(|side| {
                    let limit = self.removal.position_limits[side].max(1) as f64;
                    if solved.sides[side].complete {
                        1.0
                    } else {
                        (solved.sides[side].positions as f64 / limit).min(1.0)
                    }
                })
                .fold(1.0, f64::min)
        })
    }

    /// Whether the continuation held with the law ended where its time or
    /// the solver's resources did.
    pub fn continuation_ended_by_budget(&self) -> bool {
        self.continuation
            .state()
            .0
            .is_some_and(|solved| solved.ended_by_budget)
    }

    pub fn validate(&self) -> Result<()> {
        let event_mass: f64 = self.events.iter().map(|row| row.probability).sum();
        if !super::model::is_sha256(&self.market_parameters_sha256)
            || !(self.expected_seconds.is_finite() && self.expected_seconds > 0.0)
            || !(self.in_flight_seconds.is_finite() && self.in_flight_seconds >= 0.0)
            || self.time.validate(&self.events).is_err()
            || self.marked_service.as_ref().is_some_and(|marks| !marks.covers(&self.events))
            || self.removal.validate().is_err()
            || self
                .calendar
                .seconds()
                .iter()
                .any(|seconds| !(seconds.is_finite() && *seconds > 0.0))
            || self
                .calendar
                .seconds()
                .windows(2)
                .any(|pair| pair[0] >= pair[1])
            || !(event_mass <= 1.0 + self.events.len() as f64 * f64::EPSILON)
            || self.events.iter().any(|row| {
                row.trade
                    .is_some_and(|(aggressor, _)| !matches!(aggressor, -1 | 1))
                    || row.shift.is_some_and(|(side, _)| !matches!(side, -1 | 1))
                    || (row.shift.is_some() && !row.touch_changed)
                    || !(row.probability.is_finite() && row.probability >= 0.0)
                    || !(row.elapsed_seconds.is_finite() && row.elapsed_seconds >= 0.0)
                    || !(row.support_upper_seconds.is_finite()
                        && row.support_upper_seconds >= row.elapsed_seconds)
                    || !row.price_change_ticks.is_finite()
                    || !row.carried_ticks.is_finite()
            })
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
    contract: &crate::contracts::Contract,
    mark_atoms: i64,
    quoted_price: i64,
    gross_lots: u64,
) -> Result<f64> {
    let margin = point_capital_atoms(contract, mark_atoms, quoted_price, gross_lots)?;
    Ok(margin as f64 / 10_f64.powi(i32::from(contract.money_decimals)))
}

pub(super) fn point_capital_atoms(
    contract: &crate::contracts::Contract,
    mark_atoms: i64,
    quoted_price: i64,
    gross_lots: u64,
) -> Result<i128> {
    let units = contract.units();
    let quoted_atoms = i128::from(quoted_price)
        .checked_mul(i128::from(units.tick))
        .ok_or("capital price overflow")?;
    let price_atoms = i64::try_from(i128::from(mark_atoms).max(quoted_atoms))
        .map_err(|_| "capital price overflow")?;
    let quantity_atoms = i64::try_from(i128::from(gross_lots) * i128::from(units.lot))
        .map_err(|_| "capital quantity overflow")?;
    contract.required_margin(contract.notional(price_atoms, quantity_atoms)?)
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
    /// Maximum fee deviation from the adverse endpoint per executed lot.
    pub split_fee_width: f64,
    /// The cycle given each first row of the cut's review, the Post
    /// accepted.
    pub rows: Vec<CycleRow>,
    pub rejection: RejectionLaw,
    /// First-review time law by accepted allocation row.
    pub first_review_time: FirstReviewTimeLaw,
    pub receipt_thinning: f64,
    pub receipt_resolution: f64,
    /// The longest supported event time of this quote's review, in seconds.
    pub review_seconds: f64,
    /// The Post's own answer delay (`PostDelay`): the cycle of `rows`
    /// starts when the order enters the book.
    pub post: PostDelay,
    /// The share of the Cancel answer law with no answer by its last step:
    /// `rows` take such a Cancel as answered at the flight's settled time
    /// (`CycleRow`); its order has no end read.
    pub unanswered: f64,
    /// Statistical resolution of the Cancel answer law, per unit of the
    /// first-order variations in each row’s flight bounds.
    pub cancel_resolution: f64,
    /// The cycle truncated at each calendar node of its queue service law
    /// (`QueueServiceLaw::calendar_seconds`), in node order. Solved only
    /// for a point rejection share, with acceptance and service multiplied
    /// (`truncated_cycle`): not yet the joint law of `rows`.
    pub truncated: Vec<CycleTruncation>,
}

#[derive(Debug, Clone, PartialEq)]
/// The allocation-row-conditioned time law of the first queue-review event.
/// That event precedes every completion of the cycle, so its within-step
/// ramp gives an upper bound on cycle-completion ramp mass. It does not
/// identify the joint law of the eventual inventory and completion time.
pub(crate) struct FirstReviewTimeLaw {
    pub rate: f64,
    pub excitation: Vec<f64>,
    pub decays: Vec<f64>,
    pub normalization: f64,
    pub rows: Vec<FirstReviewMeasure>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FirstReviewMeasure {
    pub probability: f64,
    pub support_upper_seconds: f64,
    pub time_row: QueueTimeRow,
}

/// The delay s_P from a Post to its answer, over which an accepted order
/// is not yet in the book (#407 P0 A; `TruncationError` (5) for the node
/// truncations). The cycle of `ReferenceCycle::rows` runs from the order's
/// entry: the real cycle ends at s_P + σ with the same fills, whatever the
/// dependence of s_P on the cycle (only the marginals are used: a value
/// read at t − s_P − σ instead of t − σ moves by its slope times s_P, and
/// the order's inventory and margin are held s_P longer). `seconds` bounds
/// E[s_P; accepted] from below and above: each mass of the accepted answer
/// law at its published mean answer time, which is the full samples' (the
/// thinning leaves nothing open of an expectation of the time itself); a
/// mass the accepted share cuts at the two ends of its bucket. `widened` is
/// what the resolution of the evidence behind the law adds to either end,
/// the law's `resolution` times the last step's time (the law lies within
/// the sketches' gaps and the unrolled remainder of the full one,
/// `ConfirmationLatencyLaw::resolution`): a statistical prediction error
/// of the identified command law, published apart from the numerical
/// bracket (final design §4, §11). `last` is the law's last step; `never`
/// the accepted share with no answer in the law.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct PostDelay {
    pub seconds: (f64, f64),
    pub widened: f64,
    pub last: f64,
    pub never: f64,
}

/// The cycle of an accepted Post whose cut's review begins with row r
/// (`LivePointRow`), conditional on that row: the joint law of the time σ
/// the cycle ends and the lots F it has filled (#407 P0 A: every successor
/// keeps its own mass and its own first moment of σ; no successor is given
/// the row's common mean duration). Lot j enters at x_j = a_τ + j, a_τ the
/// queue ahead thinned by the removals to the row's time τ, and its uncut
/// tables after the row are (W, C, F, D, R, C_R) (`whole_by_row`); lots fill in
/// queue order, so with W_0 = 1 and R_0 = D_0 = F_0 = C^R_0 = 0:
/// - Keep fills every lot with W_L, at E[time; filled] = F_L;
/// - the Keep phase ends on an own-side change with exactly j lots filled
///   with mass W_j − W_{j+1}, of it R_{j+1} − R_j receding (the rest
///   improving), at E[time; that end] = (D_{j+1} − F_{j+1}) − (D_j − F_j)
///   over both kinds together: D is the lot's resting time to its fill or
///   to the change, F the part of it that ends in the fill;
/// - the policy's Cancel then flies until its answer (`Flight` at its
///   settled time): an improving end fills nothing and ends at the answer;
///   after a receding end the L − j lots left rest at the front positions
///   1, 2, … and fill by the in-flight windows, the order ending at the
///   answer with i of them filled, or at its last lot's fill. A share the
///   answer law leaves unanswered at its last step is taken as answered at
///   the settled time (`ReferenceCycle::unanswered`: it has no end read).
/// `ended[k]` = P(F = k | row) and `ended_seconds[k]` = E[σ; F = k | row],
/// k = 0..=L; `holding[k]` the seconds at origin + s·k within the cycle
/// (`InventoryPolicy` adds the holding reward of each inventory from its
/// Wait law); `profit` the fills' edge at the cut's prediction price, less
/// fees, plus the price change to each fill; `requests` the Post and the
/// Cancel that finds the order unfilled; `capital_seconds` each unfilled
/// lot's margin over its time unfilled.
///
/// Each kind of own-side change has its own time moment
/// (`ContinuationLot::recede_seconds`, and the rest of D − F for the
/// improving ones): nothing is shared out between them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CycleRow {
    pub probability: f64,
    pub ended: Vec<f64>,
    pub ended_seconds: Vec<f64>,
    pub holding: Vec<f64>,
    pub profit: f64,
    pub requests: f64,
    pub capital_seconds: f64,
    /// What the Cancel answer law's published steps leave open
    /// (`ConfirmationLatencyLaw::discretization`: the published law within
    /// d of the full one at every time), per unit of d: an expectation of a
    /// function of the answer time moves by at most d times that
    /// function's variation over the flight. `flight_fills[k]` (k = 0..=L,
    /// beside it): the variation of P(F ≥ k), the receding ends with j < k
    /// lots filled times the fill probability of their lot k − j by the
    /// flight's settled time; `seconds`:
    /// the changed mass times the settled time (the end's time, the
    /// holding and the margin while flying); `money`: the edge of those
    /// fills and the size of their published price change by the settled
    /// time (the published windows' own: their |·|⁺ tables are solved only
    /// with calendar nodes).
    pub flight: FlightSlack,
    pub flight_fills: Vec<f64>,
    /// What the thinning of the Cancel answer law leaves open of this
    /// row's cycle, absolute (not per unit of anything): the flight is
    /// read as an expectation over the answer time at the published masses'
    /// means (`cancel_flight`, `FlightMoment`), so these are second-order
    /// in the masses' spread and zero where the flight's functions are
    /// linear over each mass. `thinned_fills[k]` bounds the error of
    /// P(F ≥ k) as `flight_fills[k]` bounds its variation; `thinned.money`
    /// the error of the flight's money (edge and price change) as
    /// `flight.money` its size; `thinned.seconds` the error of the ends'
    /// time moments and of the seconds held and margined in the flight,
    /// each of them within it. The law's `resolution` (statistical) still
    /// reads the variations above.
    pub thinned: FlightSlack,
    pub thinned_fills: Vec<f64>,
    /// The mass of the row on which the policy's Cancel is never answered
    /// (the own-side changes times the answer law's share with no answer
    /// by its last step). The law above takes such an order as ended at
    /// the flight's settled time with the fills it has then; in the model
    /// it stays out for good (behind the touch after an improving change,
    /// at the front after a receding one) and its cycle does not end. This
    /// is no error bound of the fields above in seconds or money (those
    /// have none on this mass): it is the probability the published law
    /// misplaces, for a reader to price at its values' whole range, as the
    /// mass still running at a truncation's last node is.
    pub unanswered: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct FlightSlack {
    pub seconds: f64,
    pub money: f64,
}

/// One branch of a reference cycle of probability `probability` from its
/// lots' laws `steps` (lot j at j − 1: `CalendarTables::whole_by_row` of
/// the branch's first row, or `lot` for the whole cycle), the Cancel
/// flight carried to its settled time (`flight` at `settled`: every answer
/// step and in-flight window past), the edge per fill, the money of a
/// lot-tick and the margin each lot adds (`margins`, from index 1)
/// (`CycleRow`). Linear in `steps`, so the rows' branches mix into the
/// whole cycle's.
fn cycle_branch(
    probability: f64,
    steps: &[ContinuationLot],
    flight: &Flight,
    moment: &FlightMoment,
    settled: f64,
    edge: f64,
    money_per_tick: f64,
    margins: &[f64],
) -> CycleRow {
    let count = steps.len();
    // The flight's ends by fills: answered by the settled time, or (the
    // share never answered) taken there.
    let ended: Vec<f64> = flight
        .answered
        .iter()
        .zip(&flight.open)
        .map(|(answered, open)| answered + open)
        .collect();
    let ended_mark: Vec<f64> = flight
        .answered_mark
        .iter()
        .zip(&flight.open_mark)
        .map(|(answered, open)| answered + open)
        .collect();
    let ended_seconds: Vec<f64> = flight
        .answered_seconds
        .iter()
        .zip(&flight.open)
        .map(|(seconds, open)| seconds + settled * open)
        .collect();
    let mut row = CycleRow {
        probability,
        ended: vec![0.0; count + 1],
        ended_seconds: vec![0.0; count + 1],
        holding: vec![0.0; count + 1],
        profit: 0.0,
        requests: 1.0,
        capital_seconds: 0.0,
        flight: FlightSlack::default(),
        flight_fills: vec![0.0; count + 1],
        thinned: FlightSlack::default(),
        thinned_fills: vec![0.0; count + 1],
        unanswered: 0.0,
    };
    // Lot j's tables, lot 0 filled at the Post.
    let lot = |j: usize| {
        if j == 0 {
            ContinuationLot {
                fill: 1.0,
                ..ContinuationLot::default()
            }
        } else {
            steps[j - 1]
        }
    };
    // Keep: the order filled in full, each lot's fills and resting time.
    if let Some(last) = steps.last() {
        row.ended[count] += last.fill;
        row.ended_seconds[count] += last.fill_seconds;
        // The policy's Cancel: an own-side change finds the order unfilled.
        row.requests += 1.0 - last.fill;
    }
    for (index, step) in steps.iter().enumerate() {
        row.profit += step.fill * edge + money_per_tick * step.mark;
        row.capital_seconds += margins[index + 1] * step.rest_seconds;
        row.holding[index] += step.rest_seconds - lot(index).rest_seconds;
    }
    // The own-side changes by the lots filled at them, each followed by its
    // Cancel flight.
    for j in 0..count {
        let (here, next) = (lot(j), lot(j + 1));
        let changed = (here.fill - next.fill).max(0.0);
        let receded = (next.recede - here.recede).clamp(0.0, changed);
        let improved = changed - receded;
        let receded_mark = next.recede_mark - here.recede_mark;
        // The time moment of the changes with j filled, D − F of the two
        // lots, and of the receding ones among them, S_R of the two lots
        // (each kind of end has its own table: `ContinuationLot`); the
        // improving ones' is the rest.
        let seconds = ((next.rest_seconds - next.fill_seconds)
            - (here.rest_seconds - here.fill_seconds))
            .max(0.0);
        let receded_seconds = (next.recede_seconds - here.recede_seconds).clamp(0.0, seconds);
        let improved_seconds = seconds - receded_seconds;
        let unfilled_margin: f64 = margins[j + 1..].iter().sum();
        let remaining = count - j;
        // Exactly i of the remaining lots filled in the flight; past the
        // last the order has no lot.
        let at = |i: usize, table: &[f64]| if i > remaining { 0.0 } else { table[i] };
        if improved > 0.0 {
            row.ended[j] += improved;
            row.ended_seconds[j] += improved_seconds + improved * ended_seconds[0];
            row.holding[j] += improved * flight.occupied[0];
            row.capital_seconds += improved * unfilled_margin * flight.occupied[0];
        }
        if receded > 0.0 {
            for i in 0..remaining {
                let answered = at(i, &ended) - at(i + 1, &ended);
                row.ended[j + i] += receded * answered;
                row.ended_seconds[j + i] += receded_seconds * answered
                    + receded * (at(i, &ended_seconds) - at(i + 1, &ended_seconds));
                row.holding[j + i] += receded * (flight.occupied[i] - flight.occupied[i + 1]);
            }
            // Every remaining lot filled before the answer: the Cancel is
            // still an open obligation (final design §9: a cycle ends with
            // every pending obligation confirmed), so the cycle ends at its
            // answer, and holds the whole order filled until then.
            row.ended[count] += receded * ended[remaining];
            row.ended_seconds[count] +=
                receded_seconds * ended[remaining] + receded * ended_seconds[remaining];
            row.holding[count] += receded * flight.occupied[remaining];
            for i in 1..=remaining {
                row.profit += receded * ended[i] * edge
                    + money_per_tick * (receded_mark * ended[i] + receded * ended_mark[i]);
                row.capital_seconds +=
                    receded * margins[j + i] * (flight.occupied[0] - flight.occupied[i]);
            }
        }
        row.flight.seconds += changed * settled;
        row.unanswered += changed * flight.alive;
        for i in 1..=remaining {
            // By the settled time (the windows are nondecreasing in it).
            let (filled, marked) = (flight.window[i], flight.window_mark[i].abs());
            row.flight_fills[j + i] += receded * filled;
            row.flight.money += receded * filled * edge.abs()
                + money_per_tick.abs() * (receded_mark.abs() * filled + receded * marked);
            // The same reads' errors under the moment read: P(F ≥ j + i)
            // reads the flight's fills of front position i, the money
            // their edge and price change.
            row.thinned_fills[j + i] += receded * moment.fills[i];
            row.thinned.money += receded * moment.fills[i] * edge.abs()
                + money_per_tick.abs() * (receded_mark.abs() * moment.fills[i] + receded * moment.mark[i]);
        }
        // The ends' time moments read, per front position, the answer time
        // times the fills and (the changes' own time) the fills alone, each
        // position in two adjacent ends; the seconds held and margined read
        // the front's time ∫K, again in two ends. Position 0 (the improving
        // changes' whole read) is exact.
        row.thinned.seconds += (0..=remaining).map(|i| {
            2.0 * (receded * (moment.seconds[i] + moment.occupied[i]) + receded_seconds * moment.fills[i])
        }).sum::<f64>();
    }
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

/// The cycle under one allocation: `CycleRow`'s fields over the accepted
/// rows, unconditional, and the rejected branch apart: its mass, back at
/// the origin with nothing filled at its receipt (`rejected_seconds` =
/// E[receipt; rejected]), its request and its margin over that time in
/// `requests` and `capital_seconds`. `seconds` = E[σ].
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct CycleLaw {
    pub ended: Vec<f64>,
    pub ended_seconds: Vec<f64>,
    pub holding: Vec<f64>,
    pub rejected: f64,
    pub rejected_seconds: f64,
    pub profit: f64,
    pub requests: f64,
    pub capital_seconds: f64,
    pub seconds: f64,
    pub flight: FlightSlack,
    pub flight_fills: Vec<f64>,
    /// Absolute Cancel moment bounds over the accepted rows.
    pub thinned: FlightSlack,
    pub thinned_fills: Vec<f64>,
    /// Σ over the accepted rows of `CycleRow::unanswered`.
    pub unanswered: f64,
}

/// (gain, score) of a law at a state, compared gain first (`smdp`'s
/// improvement order), gain differences within `tolerance` equal.
fn lexicographic_negative((gain, score): (f64, f64), tolerance: f64) -> bool {
    gain < -tolerance || (gain.abs() <= tolerance && score < 0.0)
}

/// The ramp reads a linear endpoint. The inside mass reads an error
/// bound over the entire step and can be larger than the ramp.
#[derive(Clone)]
pub(crate) struct CycleStepWeights {
    pub accepted_ramp: f64,
    pub accepted_ramp_by_row: Vec<f64>,
    /// Per-row upper bounds for the ramp mass reaching each filled-lot
    /// successor. They need not sum to the row bound because the accepted
    /// time/inventory coupling is only partially identified.
    pub accepted_ramp_by_successor_by_row: Vec<Vec<f64>>,
    pub rejected_ramp: Interval,
    pub widened_rejected_ramp: Interval,
    pub accepted_inside: f64,
    pub rejected_inside: f64,
}

impl ReferenceCycle {
    fn validate_allocation(&self, allocation: &CycleAllocation) -> Result<()> {
        if self.rows.is_empty()
            || allocation.accepted.len() != self.rows.len()
            || !(allocation.rejected.is_finite() && (0.0..=1.0).contains(&allocation.rejected))
            || !(allocation.rejected_seconds.is_finite() && allocation.rejected_seconds >= 0.0)
        {
            return Err("invalid reference cycle allocation dimensions or rejection measure".into());
        }

        let tolerance = super::reward::branch_mass_tolerance(
            self.rows.len().saturating_mul(2).saturating_add(2),
        );
        let share = self.rejection.share;
        let (tail_mass, tail_from, tail_mean) = self.rejection.tail;
        if !(share.lower.is_finite()
            && share.upper.is_finite()
            && 0.0 <= share.lower
            && share.lower <= share.upper
            && share.upper <= 1.0
            && tail_mass.is_finite()
            && tail_mass >= 0.0
            && tail_from.is_finite()
            && tail_from >= 0.0
            && tail_mean.is_none_or(|mean| mean.is_finite() && mean >= tail_from))
        {
            return Err("invalid reference cycle rejection support".into());
        }
        if allocation.rejected < share.lower - tolerance
            || allocation.rejected > share.upper + tolerance
        {
            return Err("reference cycle rejection mass lies outside its declared support".into());
        }
        if self.rows.iter().zip(&allocation.accepted).any(|(row, &accepted)| {
            !(row.probability.is_finite()
                && (0.0..=1.0).contains(&row.probability)
                && accepted.is_finite()
                && accepted >= 0.0
                && accepted <= row.probability)
        }) {
            return Err("reference cycle allocation exceeds an accepted review row".into());
        }
        let row_mass = Interval::sum(
            self.rows.iter().map(|row| Interval::point(row.probability)),
        )?;
        if row_mass.upper > 1.0 + tolerance {
            return Err("reference cycle review rows exceed unit probability mass".into());
        }

        let mut rejected_mass = Interval::point(0.0);
        for (row, &accepted) in self.rows.iter().zip(&allocation.accepted) {
            rejected_mass = rejected_mass.add(
                Interval::point(row.probability).sub(Interval::point(accepted))?,
            )?;
        }
        let discrepancy = rejected_mass.sub(Interval::point(allocation.rejected))?;
        if discrepancy.lower < -tolerance || discrepancy.upper > tolerance {
            return Err("reference cycle allocation does not conserve accepted and rejected mass".into());
        }

        let mut receipt_mass = Interval::point(tail_mass);
        let mut receipt_moment_lower = Interval::point(tail_from).scale(tail_mass)?;
        let mut receipt_moment_upper = Interval::point(0.0);
        let mut previous_receipt_end = 0.0;
        for &(lower, upper, mass) in &self.rejection.clock {
            if !(lower.is_finite()
                && upper.is_finite()
                && 0.0 <= lower
                && lower <= upper
                && lower >= previous_receipt_end
                && mass.is_finite()
                && mass >= 0.0)
            {
                return Err("invalid reference cycle receipt-time bucket".into());
            }
            receipt_mass = receipt_mass.add(Interval::point(mass))?;
            receipt_moment_lower = receipt_moment_lower.add(
                Interval::point(lower).scale(mass)?,
            )?;
            receipt_moment_upper = receipt_moment_upper.add(
                Interval::point(upper).mul(Interval::point(mass))?,
            )?;
            previous_receipt_end = upper;
        }
        let clock_mass = if self.rejection.fixed { share.upper } else { 1.0 };
        if receipt_mass.lower > clock_mass + tolerance
            || receipt_mass.upper + tolerance < clock_mass
            || tail_from < previous_receipt_end
        {
            return Err("reference cycle receipt clock does not cover its declared mass".into());
        }
        if let Some(mean) = tail_mean {
            receipt_moment_upper = receipt_moment_upper.add(
                Interval::point(mean).mul(Interval::point(tail_mass))?,
            )?;
        }
        let moment_tolerance = super::reward::branch_mass_tolerance(
            self.rows
                .len()
                .saturating_add(self.rejection.clock.len())
                .saturating_add(2),
        ) * receipt_moment_upper.upper.abs().max(tail_from).max(1.0);
        let rejected_moment_lower = if self.rejection.fixed {
            receipt_moment_lower.lower
        } else {
            let mut remaining = allocation.rejected;
            let mut earliest = 0.0_f64;
            for &(lower, _, mass) in &self.rejection.clock {
                let selected = remaining.min(mass);
                earliest += lower * selected;
                remaining = (remaining - selected).max(0.0);
            }
            let selected_tail = remaining.min(tail_mass);
            earliest += tail_from * selected_tail;
            remaining = (remaining - selected_tail).max(0.0);
            if remaining > tolerance {
                return Err("reference cycle rejection mass exceeds its receipt clock".into());
            }
            earliest
        };
        let exceeds_bounded_receipt_moment = (tail_mean.is_some() || tail_mass == 0.0)
            && allocation.rejected_seconds > receipt_moment_upper.upper + moment_tolerance;
        if allocation.rejected_seconds + moment_tolerance < rejected_moment_lower
            || exceeds_bounded_receipt_moment
        {
            return Err("reference cycle rejection time moment is outside its receipt clock".into());
        }
        if allocation.rejected == 0.0 && allocation.rejected_seconds != 0.0 {
            return Err("reference cycle has rejection time without rejection mass".into());
        }
        Ok(())
    }

    /// Weights on the new endpoint of a linear Volterra step. For an
    /// end at age s this weight is (1 - s / step)^+. The accepted branch
    /// is conditioned on the allocation row and bounded by its first-review
    /// time law. The rejection returns to the same state and reads the
    /// receipt clock, which may select any submeasure of the all-outcome
    /// clock with the allocation's rejected mass.
    pub(crate) fn current_step_weights(
        &self, allocation: &CycleAllocation, step: f64, work: &mut dyn SolverWork,
    ) -> Result<CycleStepWeights> {
        let rejected = allocation.rejected;
        if !(step.is_finite() && step > 0.0 && (0.0..=1.0).contains(&rejected)) {
            return Err("invalid cycle step or rejection allocation".into());
        }
        self.validate_allocation(allocation)?;
        if self.first_review_time.rows.len() != self.rows.len() {
            return Err("cycle step law does not match its acceptance rows".into());
        }
        let zero = Interval::point(0.0);
        let duration = Interval::point(step);
        let rejected_mass = Interval::point(rejected);
        let successor_count = self.rows.iter().map(|row| row.ended.len()).sum::<usize>();
        reserve_solver_items::<f64>(work, self.rows.len().saturating_add(successor_count))?;
        work.charge(self.rows.len().saturating_add(successor_count))?;
        let mut accepted_ramp_by_row = Vec::with_capacity(self.rows.len());
        let mut accepted_ramp_by_successor_by_row = Vec::with_capacity(self.rows.len());
        let mut accepted_ramp = zero;
        let mut accepted_inside = zero;
        for ((row, measure), &accepted) in self.rows.iter().zip(&self.first_review_time.rows)
            .zip(&allocation.accepted)
        {
            work.charge(1)?;
            if !(accepted.is_finite() && accepted >= 0.0 && accepted <= row.probability)
                || !(measure.probability.is_finite() && measure.probability > 0.0)
                || (measure.probability - row.probability).abs() > 8.0 * f64::EPSILON
                    * row.probability.max(1.0)
            {
                return Err("invalid allocation-conditioned first-review row".into());
            }
            if accepted == 0.0 {
                accepted_ramp_by_row.push(0.0);
                accepted_ramp_by_successor_by_row.push(vec![0.0; row.ended.len()]);
                continue;
            }
            let ended_given_row = row.ended.iter().sum::<f64>();
            if !(ended_given_row.is_finite() && (0.0..=1.0).contains(&ended_given_row)) {
                return Err("invalid accepted-row cycle completion mass".into());
            }
            // The accepted submeasure may select any part of this review
            // row. Its intersection with cycles that have ended is at most
            // both the accepted mass and the row's total end mass. Scaling
            // the row's end probability by accepted / row probability would
            // assume that acceptance is independent of the row's outcome.
            let eligible_ends = Interval::point(accepted).min(
                Interval::point(measure.probability)
                    .mul(Interval::point(ended_given_row))?,
            );
            let (first_review_mass, first_review_time_saved) =
                self.first_review_time.mass_and_time_saved(measure, step, work)?;
            let support_ramp = Interval::point(1.0)
                .sub(Interval::point(measure.time_row.lower_seconds).div_positive(duration)?)?
                .max(zero);
            let ramp = eligible_ends
                .mul(support_ramp)?
                .min(first_review_time_saved.div_positive(duration)?.max(zero));
            accepted_ramp_by_row.push(ramp.upper);
            let mut successor_caps = Vec::with_capacity(row.ended.len());
            for &ended in &row.ended {
                let eligible = Interval::point(accepted).min(
                    Interval::point(measure.probability).mul(Interval::point(ended))?,
                );
                let cap = eligible.mul(support_ramp)?
                    .min(first_review_time_saved.div_positive(duration)?.max(zero));
                successor_caps.push(cap.upper);
            }
            accepted_ramp_by_successor_by_row.push(successor_caps);
            accepted_ramp = accepted_ramp.add(ramp)?;
            accepted_inside = accepted_inside.add(eligible_ends.min(first_review_mass.max(zero)))?;
        }
        let mut weights = CycleStepWeights {
            accepted_ramp: accepted_ramp.upper,
            accepted_ramp_by_row,
            accepted_ramp_by_successor_by_row,
            rejected_ramp: zero,
            widened_rejected_ramp: zero,
            accepted_inside: accepted_inside.upper,
            rejected_inside: 0.0,
        };
        if rejected == 0.0 {
            return Ok(weights);
        }
        let widening = |gap: Interval| -> Result<Interval> {
            if self.rejection.fixed { gap.mul(rejected_mass) } else { Ok(gap) }
        };
        let thinner = Interval::point(self.receipt_thinning);
        let wider = thinner.add(Interval::point(self.receipt_resolution))?;
        let gaps = [widening(thinner)?, widening(wider)?];
        let mut integral = [zero; 2];
        let mut previous = zero;
        let mut cdf_upper = zero;
        let mut from = 0.0;
        let mut add = |left: f64, right: f64, lower: Interval, upper: Interval| -> Result<()> {
            let right = right.min(step);
            if left >= right {
                return Ok(());
            }
            let fraction = Interval::point(right).sub(Interval::point(left))?
                .div_positive(duration)?;
            for (bound, gap) in integral.iter_mut().zip(gaps) {
                let mut low = lower.sub(gap)?.lower;
                if !self.rejection.fixed {
                    low = Interval::point(low).add(rejected_mass)?
                        .sub(Interval::point(1.0))?.lower;
                }
                let high = upper.add(gap)?.upper;
                let incidence = Interval::new(low.clamp(0.0, rejected), high.clamp(0.0, rejected))?;
                *bound = bound.add(fraction.mul(incidence)?)?;
            }
            Ok(())
        };
        for &(bottom, top, mass) in &self.rejection.clock {
            work.charge(1)?;
            // A zero-width bucket at zero enters every positive age.
            // Each stored mass is the rounded difference of two CDF points.
            let bucket = Interval::new(mass.next_down().max(0.0), mass.next_up())?;
            let cumulative = previous.add(bucket)?;
            if bottom < step {
                cdf_upper = cumulative;
            }
            add(from, bottom, previous, previous)?;
            add(bottom, top, previous, cumulative)?;
            previous = cumulative;
            from = top;
            if from >= step {
                break;
            }
        }
        let tail_from = self.rejection.tail.1.max(from);
        let clock_mass = if self.rejection.fixed { rejected_mass } else { Interval::point(1.0) };
        add(from, tail_from, previous, previous)?;
        add(tail_from, step, previous, clock_mass)?;
        for bound in &mut integral {
            *bound = Interval::new(bound.lower.clamp(0.0, rejected), bound.upper.clamp(0.0, rejected))?;
        }
        weights.rejected_ramp = integral[0];
        weights.widened_rejected_ramp = integral[1];
        if step > tail_from {
            cdf_upper = clock_mass;
        }
        weights.rejected_inside = cdf_upper.add(gaps[0])?.upper.clamp(0.0, rejected);
        Ok(weights)
    }

    /// The cycle under `allocation`.
    pub(crate) fn law(&self, allocation: &CycleAllocation) -> Result<CycleLaw> {
        self.validate_allocation(allocation)?;
        self.mix_rows(
            self.rows.iter().zip(allocation.accepted.iter().copied()),
            allocation.rejected,
            allocation.rejected_seconds,
        )
    }

    pub(crate) fn accepted_row_law(&self, index: usize) -> Result<CycleLaw> {
        let row = self.rows.get(index).ok_or("reference cycle row is out of bounds")?;
        self.mix_rows(std::iter::once((row, 1.0)), 0.0, 0.0)
    }

    fn mix_rows<'a>(
        &self,
        rows: impl Iterator<Item = (&'a CycleRow, f64)>,
        rejected: f64,
        rejected_seconds: f64,
    ) -> Result<CycleLaw> {
        let width = self.rows.first().map_or(0, |row| row.ended.len());
        if width < 2 {
            return Err("reference cycle allocation does not match its rows".into());
        }
        let mut law = CycleLaw {
            ended: vec![0.0; width],
            ended_seconds: vec![0.0; width],
            holding: vec![0.0; width],
            rejected,
            rejected_seconds,
            profit: 0.0,
            requests: rejected,
            capital_seconds: self.rejection.margin * rejected_seconds,
            seconds: 0.0,
            flight: FlightSlack::default(),
            flight_fills: vec![0.0; width],
            thinned: FlightSlack::default(),
            thinned_fills: vec![0.0; width],
            unanswered: 0.0,
        };
        for (row, mass) in rows {
            if mass == 0.0 {
                continue;
            }
            for k in 0..width {
                law.ended[k] += mass * row.ended[k];
                law.ended_seconds[k] += mass * row.ended_seconds[k];
                law.holding[k] += mass * row.holding[k];
                law.flight_fills[k] += mass * row.flight_fills[k];
                law.thinned_fills[k] += mass * row.thinned_fills[k];
            }
            law.profit += mass * row.profit;
            law.requests += mass * row.requests;
            law.capital_seconds += mass * row.capital_seconds;
            law.unanswered += mass * row.unanswered;
            law.flight.seconds += mass * row.flight.seconds;
            law.flight.money += mass * row.flight.money;
            law.thinned.seconds += mass * row.thinned.seconds;
            law.thinned.money += mass * row.thinned.money;
        }
        law.seconds = law.ended_seconds.iter().sum::<f64>() + rejected_seconds;
        if !(law.seconds.is_finite()
            && law.seconds > 0.0
            && law.profit.is_finite()
            && law.capital_seconds.is_finite())
        {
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
        &self,
        accepted: &[(f64, f64)],
        rejected: (f64, f64),
        per_second: f64,
        tolerance: f64,
        work: &mut dyn SolverWork,
    ) -> Result<CycleAllocation> {
        if accepted.len() != self.rows.len() || !per_second.is_finite() {
            return Err("reference cycle allocation needs one value per row".into());
        }
        let rejection = &self.rejection;
        work.charge(
            self.rows
                .len()
                .saturating_add(rejection.clock.len())
                .saturating_mul(2 + self.rows.len().max(rejection.clock.len()).ilog2() as usize),
        )?;
        reserve_solver_items::<(f64, f64, f64, usize)>(
            work,
            self.rows.len().saturating_add(rejection.clock.len()),
        )?;
        // Per row: (cost of rejecting a unit, capacity, row).
        let mut rows: Vec<((f64, f64), f64, usize)> = self
            .rows
            .iter()
            .zip(accepted)
            .enumerate()
            .map(|(at, (row, value))| {
                (
                    (rejected.0 - value.0, rejected.1 - value.1),
                    row.probability,
                    at,
                )
            })
            .collect();
        rows.sort_by(|left, right| {
            left.0
                .0
                .total_cmp(&right.0.0)
                .then(left.0.1.total_cmp(&right.0.1))
        });
        // Per receipt atom: (seconds at its worst end, capacity).
        let (tail_mass, tail_from, tail_mean) = rejection.tail;
        let mut times: Vec<(f64, f64)> = rejection
            .clock
            .iter()
            .map(|&(lo, hi, mass)| (if per_second < 0.0 { hi } else { lo }, mass))
            .collect();
        // The tail's whole expected wait, charged once (waiting costly).
        let mut tail_seconds = 0.0;
        if tail_mass > 0.0 && rejection.share.upper > 0.0 {
            if per_second < 0.0 {
                tail_seconds = tail_mass
                    * tail_mean.ok_or(
                        "Unknown: a rejected Post's receipt has no bound past the settlement clock",
                    )?;
            } else {
                times.push((tail_from, tail_mass));
            }
        }
        times.sort_by(|left, right| (per_second * left.0).total_cmp(&(per_second * right.0)));
        let (least, most) = (rejection.share.lower, rejection.share.upper);
        let mut allocation = CycleAllocation {
            accepted: self.rows.iter().map(|row| row.probability).collect(),
            rejected: 0.0,
            rejected_seconds: 0.0,
        };
        if rejection.fixed {
            // The receipts are the rejections' own: their time is known.
            allocation.rejected_seconds = times
                .iter()
                .map(|&(seconds, mass)| seconds * mass)
                .sum::<f64>()
                + tail_seconds;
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
                    return Err(
                        "Unknown: the rejection support exceeds the Post settlement clock".into(),
                    );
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

/// End-time distribution of the nominal truncated cycle produced below.
/// The per-successor placement error is the table-read component; the
/// remaining truncation, allocation and empirical errors travel with
/// `CycleTruncation`. This is not the law of an arbitrary CycleAllocation.
pub(crate) struct CycleTimeLaw {
    pub width: usize,
    // Cumulative mass, projected first moment, and table-read placement error.
    cumulative: Vec<(f64, f64, f64)>,
    running_upper: Vec<f64>,
    // Sum over successors of the absolute first-moment projection at each
    // node. A cell's projection can move by the sum of its endpoint shifts.
    moment_placement: Vec<f64>,
}

impl CycleTimeLaw {
    pub(crate) fn cell(&self, h: usize, k: usize) -> (f64, f64) {
        let (mass, moment, _) = self.cumulative[h * self.width + k];
        let (before, earlier, _) = h.checked_sub(1)
            .map_or((0.0, 0.0, 0.0), |prior| self.cumulative[prior * self.width + k]);
        (mass - before, moment - earlier)
    }

    pub(crate) fn running_upper(&self, h: usize) -> f64 {
        self.running_upper[h]
    }

    pub(crate) fn mass_error(&self, h: usize, k: usize) -> f64 {
        self.cumulative[h * self.width + k].2
    }

    pub(crate) fn moment_placement(&self, h: usize) -> f64 {
        self.moment_placement[h]
    }
}

impl ReferenceCycle {
    /// Publish the time coordinates of the actual truncated cycle. Make
    /// tiny reversals of cumulative reads explicit in the placement error
    /// so subtraction produces a nonnegative measure in each cell.
    pub(crate) fn truncated_time_law(
        &self,
        nodes: &[f64],
        work: &mut dyn SolverWork,
    ) -> Result<CycleTimeLaw> {
        let width = self.truncated.first().map_or(0, |cut| cut.ended.len());
        if width == 0 || nodes.len() != self.truncated.len() {
            return Err("truncated cycle lacks successor time cells".into());
        }
        let count = nodes.len().saturating_mul(width);
        reserve_solver_items::<(f64, f64, f64)>(work, count)?;
        reserve_solver_items::<f64>(work, nodes.len().saturating_mul(2))?;
        work.charge(count.saturating_add(nodes.len()))?;
        let mut law = CycleTimeLaw {
            width,
            cumulative: Vec::with_capacity(count),
            running_upper: Vec::with_capacity(nodes.len()),
            moment_placement: Vec::with_capacity(nodes.len()),
        };
        let mut from = 0.0;
        for (h, (&to, cut)) in nodes.iter().zip(&self.truncated).enumerate() {
            if !to.is_finite() || to <= from || to != cut.seconds
                || [cut.ended.len(), cut.ended_seconds.len(), cut.ended_error.len(), cut.running.len()]
                    .into_iter().any(|size| size != width)
            {
                return Err("invalid truncated cycle time support".into());
            }
            let mut moment_placement = Interval::point(0.0);
            for k in 0..width {
                let (before, earlier, _) = h.checked_sub(1)
                    .map_or((0.0, 0.0, 0.0), |prior| law.cumulative[prior * width + k]);
                let mass = cut.ended[k];
                let moment = cut.ended_seconds[k];
                let error = cut.ended_error[k];
                if !mass.is_finite() || !moment.is_finite() || !error.is_finite() || error < 0.0 {
                    return Err("invalid truncated cycle time measure".into());
                }
                let monotone = mass.clamp(before, 1.0);
                let delta = monotone - before;
                let adjusted_moment = earlier + (moment - earlier).clamp(from * delta, to * delta);
                let placement = Interval::point(monotone).sub(Interval::point(mass))?;
                let displacement = placement.lower.abs().max(placement.upper.abs());
                if !adjusted_moment.is_finite() {
                    return Err("invalid truncated cycle first-moment projection".into());
                }
                let moment_displacement = Interval::point(adjusted_moment)
                    .sub(Interval::point(moment))?;
                moment_placement = moment_placement.add(Interval::new(
                    0.0,
                    moment_displacement.lower.abs().max(moment_displacement.upper.abs()),
                )?)?;
                let error = Interval::point(error).add(Interval::point(displacement))?.upper;
                law.cumulative.push((monotone, adjusted_moment, error));
            }
            law.moment_placement.push(moment_placement.upper);
            // Running is an independent read of the actual cycle tail.
            // As with the table errors, its uncertainty can contain an
            // empirical component and must not be promoted to a proof.
            let tail = Interval::sum(cut.running.iter().copied().map(Interval::point))?;
            let error = Interval::point(cut.running_error)
                .add(Interval::point(cut.error.mass_without_reads))?;
            law.running_upper.push(tail.add(error)?.upper.clamp(0.0, 1.0));
            from = to;
        }
        Ok(law)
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
    /// E[σ; σ ≤ v, F = k], on the same booking and receipt branches as ended.
    pub ended_seconds: Vec<f64>,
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
    /// Per successor k = 0..=L, an upper bound on the absolute error of
    /// `ended[k]`, the cumulative P(σ ≤ v, F = k) at this node (not of its
    /// increment over a cell), from the calendar tables' reads alone
    /// (`TruncationError` 2 by entry; the other terms stay in
    /// `TruncationError::mass_without_reads`): the
    /// order filled in full by A's bound at its last lot; a change with j
    /// lots filled by the bounds of E^I and E^R at lots j and j + 1, read
    /// once for the cells whose flights have settled by this node (their
    /// masses telescope to one node's) and at both nodes of every later
    /// cell, each change reaching every k ≥ j through its flight.
    pub ended_error: Vec<f64>,
    /// The same for the mass still running, Σ `running`: the law is of mass
    /// one, so at most Σ `ended_error`. (The true running mass also lies
    /// within `QueueCalendar::running` at the node.)
    pub running_error: f64,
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
/// 2. the tables' reads: every calendar table is the collocation's
///    interpolant in time, per position, and a read at any time is taken
///    to err by the collocation's error estimate of that kind at that
///    position (`CalendarTables::error`). That estimate is empirical, not
///    a certificate (final design §10): its proved parts (the coefficient
///    sum of the known polynomial difference, the removal mixtures' tails,
///    the mass the quadrature leaves past its panels, and the propagation
///    through the positions) are joined by two embedded estimates, the
///    interpolation's remainder (a geometric tail fitted to the right
///    side's coefficients and checked against four times the degree) and
///    the time quadrature's Kronrod–Gauss difference; `empirical_mass`
///    says how much of `mass` they carry. An end's probability at a node
///    is also held within what the Keep tail leaves of the whole law
///    (`CalendarTables::enclosed`);
/// 3. the Cancel answer law's published discretization at every read of
///    the flight's answered share, and the fills an unanswered Cancel would
///    add past the last in-flight window (its unanswered share there, all
///    remaining lots);
/// 4. the terminal flight: a receding change inside it (its mass, all
///    lots), the fill reads past and between nodes, and the residual of
///    the mixed holding read against the first-event holding intervals
///    for the stored answer steps;
/// 5. the Post's own answer delay s_P, not in the cycle: on one stream of
///    events the cycle that starts at the Post and the order that enters
///    the book at s_P agree from s_P on unless an event touches the order
///    before min(s_P, v): a trade that reaches its position or a change of
///    its own touch, with the probability the Keep law of its first lot
///    gives at the Post law's steps (`PostTouch`). The lots ahead that
///    leave or trade before s_P are no difference: the order of the cycle
///    moves up by them and the real one joins a level shorter by them.
///    Plus the
///    rejections (their answer time is not retained) and the Post law's
///    discretization; the capital of an order not yet in the book over
///    E[min(s_P, v)].
/// 6. `mass` is a total variation: the law read at v (the ends by v, then
///    the terminal flight's ends) against the computed one, both of mass
///    one, so at most one, and a value read over them errs by at most
///    (max V − min V)·mass; `money` prices it at the states' money span;
///    each of the four capped at what the quantities themselves allow.
/// Every mass term is priced at the money any state can still add, as an
/// absolute value: the lots' edge and the whole Keep law's |C|⁺, |C_R|⁺
/// (the calendar tables' limit) and the longest window's |K^C|⁺ over the
/// positions read (each a conditional
/// expectation from that state, so a bound on the state's future |money|).
/// The model's own statements are not errors of this law: the review rows'
/// hazards and quantity laws, the frozen per-lot removal rate, the queue a
/// Post joins (the level displayed at the cut), and the answer law's
/// empirical CDF for the true one.
///
/// One of them is a reduction of the market, stated here because (5) rests
/// on it: the real order joins the level as it stands at s_P, and the lots
/// that arrive at its price between the cut and s_P stand ahead of it; the
/// model has no such lots (its public events are trades and touch changes,
/// no law of arrivals at a price is identified, and the tables do not
/// track the lots behind a position). The two laws of (5) then differ also
/// where no event touched the order, by the positions those arrivals cost;
/// no term here counts that, and none can without a law of the arrivals.
/// It is a representation error of the model against the market
/// (final design §4: stated with its applicability and calibrated apart,
/// never booked as a numerical error): it vanishes with s_P and with the
/// arrivals at the price over s_P, and it is measurable from the own Posts
/// (the level displayed at a decision against the lots ahead at its
/// answer), which gives the expected positions lost; times the tables'
/// difference between adjacent positions that is its bound.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct TruncationError {
    pub mass: f64,
    /// `mass` without the tables' reads that `CycleTruncation::ended_error`
    /// holds by entry (of (2): the filled end's read of A at the last lot
    /// and the changes' reads of E^I and E^R), capped at one as `mass` is:
    /// the booking (1), the flights (3), the terminal flight (4), the
    /// Post's delay and rejections (5), the joint law (8), and of (2) the
    /// resting law's reads (the mass still running over the lots filled:
    /// A, E^I and E^R at every lot), which no entry of `ended_error`
    /// carries. A reader that prices the ends' reads by entry takes this
    /// one beside them, so each read is counted at least once.
    pub mass_without_reads: f64,
    /// How much of `mass` (before its cap at one) rests on the calendar
    /// tables' embedded estimates rather than on their proved parts
    /// (`CalendarTables::error` against `proved`): the reads (2) and the
    /// terminal flight's reads (4) taken with each. The tables carry no
    /// certified remainder, so `mass`, and `money`, `seconds` and
    /// `capital_seconds` with it, are empirical estimates in that part and
    /// certify nothing by themselves (final design §10).
    pub empirical_mass: f64,
    /// How much of `mass` (before its cap at one) is the resolution of the
    /// evidence behind the answer laws (`ConfirmationLatencyLaw::
    /// resolution`: the sample sketches' gaps and the rounds not unrolled),
    /// in (3) and (5): a statistical prediction error of the identified
    /// command law, not a numerical one (final design §4, §11). The rest of
    /// what those laws' discretization adds is their thinning.
    pub statistical_mass: f64,
    pub seconds: f64,
    pub money: f64,
    pub capital_seconds: f64,
    pub requests: f64,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReferenceCycleKey {
    origin: i64,
    side: i8,
    price: i64,
    lots: i64,
    queue: i64,
    edge: u64,
    money_per_tick: u64,
    fee_width: u64,
}

type CachedReferenceCycle = (ReferenceCycleKey, std::sync::Arc<ReferenceCycle>);

#[derive(Default)]
struct ReferenceCycles {
    table: std::sync::Weak<QueueContinuationLaw>,
    entries: Vec<CachedReferenceCycle>,
    cycle_bytes: usize,
}

impl ReferenceCycles {
    fn retained_bytes(&self) -> usize {
        self.cycle_bytes + self.entries.capacity() * std::mem::size_of::<CachedReferenceCycle>()
    }

    fn read(&self, key: ReferenceCycleKey) -> Option<std::sync::Arc<ReferenceCycle>> {
        let index = self.entries.binary_search_by_key(&key, |entry| entry.0).ok()?;
        Some(self.entries[index].1.clone())
    }

    fn remember(
        &mut self,
        key: ReferenceCycleKey,
        cycle: &std::sync::Arc<ReferenceCycle>,
        work: &mut dyn SolverWork,
    ) {
        const MAX_BYTES_PER_TABLE: usize = 512 * 1024;
        let Err(index) = self.entries.binary_search_by_key(&key, |entry| entry.0) else {
            return;
        };
        let bytes = cycle.retained_bytes();
        let entry_bytes = std::mem::size_of::<CachedReferenceCycle>();
        let available = MAX_BYTES_PER_TABLE.saturating_sub(self.retained_bytes());
        if bytes > available {
            return;
        }
        if self.entries.len() == self.entries.capacity() {
            let grow = ((available - bytes) / entry_bytes).min(16);
            if grow == 0
                || work.reserve_memory(grow * entry_bytes).is_err()
                || self.entries.try_reserve_exact(grow).is_err()
            {
                return;
            }
        }
        // Account for the capacity actually granted by the allocator.
        if self.retained_bytes().saturating_add(bytes) > MAX_BYTES_PER_TABLE {
            *self = Self::default();
            return;
        }
        self.entries.insert(index, (key, cycle.clone()));
        self.cycle_bytes += bytes;
    }
}

impl ReferenceCycle {
    fn retained_bytes(&self) -> usize {
        fn storage<T>(values: &Vec<T>) -> usize {
            values.capacity().saturating_mul(std::mem::size_of::<T>())
        }

        let mut bytes = std::mem::size_of::<Self>() + 2 * std::mem::size_of::<usize>();
        bytes = bytes.saturating_add(storage(&self.rejection.clock));
        bytes = bytes.saturating_add(storage(&self.rows));
        bytes = bytes.saturating_add(storage(&self.first_review_time.excitation));
        bytes = bytes.saturating_add(storage(&self.first_review_time.decays));
        bytes = bytes.saturating_add(storage(&self.first_review_time.rows));
        bytes = bytes.saturating_add(
            self.first_review_time.rows.iter()
                .map(|row| storage(&row.time_row.coefficients))
                .sum::<usize>(),
        );
        bytes = bytes.saturating_add(storage(&self.truncated));
        let row_arrays = self.rows.iter().flat_map(|row| {
            [&row.ended, &row.ended_seconds, &row.holding, &row.flight_fills]
        });
        let calendar_arrays = self.truncated.iter().flat_map(|cut| {
            [
                &cut.running, &cut.ended, &cut.ended_seconds, &cut.holding,
                &cut.terminal, &cut.terminal_holding, &cut.ended_error,
            ]
        });
        row_arrays.chain(calendar_arrays).map(storage).fold(bytes, usize::saturating_add)
    }
}

/// Candidate cycles retained by the background worker. A weak identity
/// ties each set to the exact solved table without retaining that table.
#[derive(Default)]
pub(crate) struct ReferenceCycleCache {
    context: Option<(String, String)>,
    tables: [ReferenceCycles; 2],
}

impl ReferenceCycleCache {
    pub(crate) fn synchronize(
        &mut self,
        contract_sha256: &str,
        execution: &ExecutionLaw,
        work: &mut dyn SolverWork,
    ) {
        let clock = execution.confirmation_latency.as_ref()
            .and_then(|latency| crate::joint::controller::fingerprint(latency).ok());
        let Some(clock) = clock else {
            *self = Self::default();
            return;
        };
        if !self.context.as_ref().is_some_and(|(contract, held_clock)| {
            contract == contract_sha256 && *held_clock == clock
        }) {
            self.tables = Default::default();
        }
        for slot in &mut self.tables {
            if slot.table.strong_count() == 0 {
                *slot = ReferenceCycles::default();
            }
        }
        let retained = self.tables.iter().map(ReferenceCycles::retained_bytes).sum();
        if work.reserve_memory(retained).is_err() {
            *self = Self::default();
        } else {
            self.context = Some((contract_sha256.to_owned(), clock));
        }
    }

    fn for_table(&mut self, table: &std::sync::Arc<QueueContinuationLaw>) -> Option<&mut ReferenceCycles> {
        self.context.as_ref()?;
        let slot = &mut self.tables[usize::from(table.calendar.len() > 1)];
        let identity = std::sync::Arc::downgrade(table);
        if !slot.table.ptr_eq(&identity) {
            *slot = ReferenceCycles { table: identity, ..Default::default() };
        }
        Some(slot)
    }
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
        &mut self,
        execution: &ExecutionLaw,
        contract: &crate::contracts::Contract,
        side: i8,
        price: i64,
        lots: i64,
        ahead: i64,
        origin: i64,
        fee: &super::reward::MakerFee,
        cache: &mut ReferenceCycleCache,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<ReferenceCycle>> {
        let count = usize::try_from(lots)
            .ok()
            .filter(|&count| count > 0)
            .ok_or("reference cycle has no quantity")?;
        if if side > 0 {
            price < self.touch.bid_ticks
        } else {
            price > self.touch.ask_ticks
        } {
            return Err(
                "Unknown: the published continuation policy rests no order behind its own touch"
                    .into(),
            );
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
        if !(0.0 <= support.share.lower
            && support.share.lower <= support.share.upper
            && support.share.upper <= 1.0)
        {
            return Err("Unknown: the Post rejection support is not a share".into());
        }
        let entry = self.entry_position(
            &clock,
            super::model::CommandOperation::Post,
            side,
            price,
            ahead,
            false,
        );
        // A fully rejected quote never reads its queue. For an accepted
        // regenerative cycle a missing distribution also leaves its holding
        // time and inventory successor unresolved.
        let insensitive = self.queue_law.as_ref().is_some_and(|law| {
            law.events.iter().all(|r| {
                r.trade
                    .filter(|(aggressor, _)| *aggressor == -side)
                    .is_none_or(|(_, m)| {
                        self.service_pmf(m).is_ok_and(|p| {
                            p.bins.iter().all(|b| b.2 == 0.0) && p.tail.is_none_or(|t| t.1 == 0.0)
                        })
                    })
            })
        });
        let queue = if support.share.lower == 1.0 || insensitive {
            0
        } else {
            entry
                .exact()
                .ok_or_else(|| self.entry_support_reason(entry, side, price))?
        };
        // The rejections' receipt clock: their own receipts for a point
        // share (all of it timed), else the clock of every Post answer.
        let fixed = support.share.lower == support.share.upper;
        let (receipts, tail_mean, total) = if fixed {
            (
                clock.closed_post_refusals()?,
                clock.post_answer_tail_seconds().ok(),
                support.share.lower,
            )
        } else {
            let (points, mean) = clock.post_answer_clock()?;
            (points, mean, 1.0)
        };
        if !(0..i64::MAX / 4).contains(&ahead) {
            return Err("Unknown: queue position outside the queue service law".into());
        }
        let law = self.queue_law.clone().ok_or(
            "Unknown: the reference review has no queue service law (no released removal law)",
        )?;
        let mut need = [0, 0];
        need[usize::from(side > 0)] = queue.saturating_add(lots);
        let solved = self.queue_continuation_calendar(&law, need, work)?;
        let side_index = usize::from(side > 0);
        let table = &solved.sides[side_index];
        let u = self.money_per_lot_tick;
        let s = f64::from(side);
        let fees = fee
            .split_lot(price)
            .ok_or("Unknown: the reference quote's Maker fee is outside its numeric domain")?;
        let edge = s * u * (self.point_reference_ticks()? - price as f64) - fees.upper;
        let key = ReferenceCycleKey {
            origin,
            side,
            price,
            lots,
            queue,
            edge: edge.to_bits(),
            money_per_tick: u.to_bits(),
            fee_width: fees.width().to_bits(),
        };
        let held = cache.for_table(&solved);
        if let Some(cycle) = held.as_ref().and_then(|cycles| cycles.read(key)) {
            return Ok(cycle);
        }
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
        let answers = clock.cancel_answers()?;
        // The Cancel flight carried to its answer: every answer step and
        // in-flight window past.
        let windows = &solved.windows;
        let last_knot = clock.in_flight_knots()?.last().copied().unwrap_or(0.0);
        if !(last_knot <= windows[windows.len() - 1]) {
            return Err(
                "Unknown: the command answer law outlasts the published in-flight windows".into(),
            );
        }
        let settled = last_knot.max(windows[windows.len() - 1]);
        let cancel = ReferenceCancelFlights::read(
            &mut self.reference_cancel[side_index], &solved, side_index, answers,
            last_knot, settled, count, work,
        )?;
        // The margin each lot adds over the one before it.
        let mut margins = Vec::with_capacity(count + 1);
        margins.push(0.0);
        let units = contract.units();
        let position = origin
            .checked_mul(units.lot)
            .ok_or("economic position overflow")?;
        let price_atoms = price
            .checked_mul(units.tick)
            .ok_or("economic order price overflow")?;
        let mut below = 0_i128;
        for j in 1..=lots {
            let quantity = j
                .checked_mul(units.lot)
                .ok_or("economic order quantity overflow")?;
            let capital = contract.opening_order_margin(position, side, quantity, price_atoms)?;
            margins
                .push((capital - below) as f64 / 10_f64.powi(i32::from(contract.money_decimals)));
            below = capital;
        }
        // Per first row of the review (the rows the continuation solved,
        // `law.events`): the lot's law given that row, so the rows' mixture
        // is the whole cycle.
        reserve_solver_items::<CycleRow>(work, law.events.len())?;
        reserve_solver_items::<ContinuationLot>(work, count)?;
        // Per row: its ends' masses and seconds and its holding, by lots
        // filled; the branch reads every lot against the flight's fills.
        reserve_solver_items::<f64>(
            work,
            law.events.len().saturating_mul(count + 1).saturating_mul(5),
        )?;
        work.charge(
            law.events
                .len()
                .saturating_mul(count + 1)
                .saturating_mul(count + 5),
        )?;
        let mut rows = Vec::with_capacity(law.events.len());
        let mut steps = Vec::with_capacity(count);
        // Each row's lots are read from the whole Keep law by first row
        // (`CalendarTables::whole_by_row`: the step's own time law, the
        // removal at every event's own time), the same law the tables' lots
        // and the truncations are read from: the calendar tables' limit
        // where the law carries a calendar, the tables' own limit otherwise.
        let whole_law = table
            .calendar
            .as_ref()
            .or(table.limit.as_ref())
            .ok_or("Unknown: the queue continuation holds no whole law by row")?;
        for (index, row) in law
            .events
            .iter()
            .enumerate()
            .filter(|(_, row)| row.probability > 0.0)
        {
            steps.clear();
            for j in 1..=lots {
                let part = whole_law.whole_by_row(index, queue + j)?;
                let mut lot = ContinuationLot::default();
                lot.add(&part, 1.0 / row.probability);
                steps.push(lot);
            }
            let row = cycle_branch(
                row.probability,
                &steps,
                &cancel.flight,
                &cancel.moment,
                settled,
                edge,
                s * u,
                &margins,
            );
            if row
                .ended
                .iter()
                .chain(&row.ended_seconds)
                .chain(&row.holding)
                .chain(&row.flight_fills)
                .chain(&row.thinned_fills)
                .any(|value| !value.is_finite())
                || !(row.profit.is_finite() && row.capital_seconds.is_finite()
                    && row.thinned.seconds.is_finite() && row.thinned.money.is_finite())
            {
                return Err("Unknown: reference cycle row is not finite".into());
            }
            rows.push(row);
        }
        // The rows' cycles are checked against the
        // cycle of the whole law's lots (`CalendarTables::whole`), which
        // they mix into: their ends' masses and the ends' whole time moment
        // (`cycle_branch` is linear in the lots but for its cuts at zero,
        // which act within the lots' errors). The ends' masses take each
        // lot's fill at most three times and its receding end four (the
        // change with j filled is fill_j − fill_{j+1}, its receding part
        // recede_{j+1} − recede_j, the improving part their difference, and
        // the filled end the last fill); the time moment telescopes over
        // the lots' rest and fill times and takes the settled time on every
        // changed mass. Rows that do not mix into it within the tables' own
        // errors and the rounding give no cycle law: Unknown, not a law
        // published with a wrong mass.
        {
            let calendar = whole_law;
            steps.clear();
            let (mut mass_error, mut seconds_error) = (0.0_f64, 0.0_f64);
            for j in 1..=lots {
                let (lot, error) = calendar.whole(queue + j)?;
                steps.push(lot);
                mass_error += 3.0 * error.fill + 4.0 * error.recede;
                seconds_error += 2.0 * (error.rest_seconds + error.fill_seconds);
            }
            let whole = cycle_branch(
                1.0,
                &steps,
                &cancel.flight,
                &cancel.moment,
                settled,
                edge,
                s * u,
                &margins,
            );
            let total: f64 = rows.iter().map(|row| row.probability).sum();
            let mixed = |field: &dyn Fn(&CycleRow) -> f64| {
                rows.iter()
                    .map(|row| row.probability * field(row))
                    .sum::<f64>()
            };
            let rounding = f64::EPSILON * (rows.len() * (count + 1)) as f64;
            let apart: f64 = (0..=count)
                .map(|k| (mixed(&|row| row.ended[k]) - total * whole.ended[k]).abs())
                .sum();
            let seconds = |row: &CycleRow| row.ended_seconds.iter().sum::<f64>();
            let seconds_apart = (mixed(&seconds) - total * seconds(&whole)).abs();
            let seconds_allowed = seconds_error
                + settled * (mass_error + rounding)
                + rounding * seconds(&whole).abs();
            if !(apart <= mass_error + rounding) || !(seconds_apart <= seconds_allowed) {
                return Err(format!(
                    "Unknown: the reference cycle's rows do not mix into the whole law's cycle (queue {queue}, {lots} lots: ends' masses apart {apart:e} past {:e}, their time moment apart {seconds_apart:e} past {seconds_allowed:e})",
                    mass_error + rounding,
                ));
            }
        }
        // The accepted Posts' answer delay (`PostDelay`), at the largest
        // accepted share of the support.
        let (answers, never) = clock.post_answers(1.0 - support.share.lower)?;
        work.charge(answers.len())?;
        let post_last = answers.last().map_or(0.0, |&(seconds, _)| seconds);
        // E[s_P; accepted] is an expectation of the answer time itself, and
        // each published point carries the mean answer time of the mass it
        // adds (`ConfirmationLatencyPoint::mean_seconds`, the full law's):
        // a whole mass is read at its mean, exactly, whatever the thinning
        // skipped. A mass the accepted share cuts (the last one, when the
        // share is below the law's) lies between the step before and its
        // own: the two ends bracket that part alone.
        let (mut early, mut late, mut from) = (0.0, 0.0, 0.0);
        for (seconds, mean, mass, whole) in clock.post_answer_means(1.0 - support.share.lower)? {
            early += mass * if whole { mean } else { from };
            late += mass * if whole { mean } else { seconds };
            from = seconds;
        }
        // The lower end holds for the accepted share the law was read at
        // only: a smaller accepted part may be the fastest answers. What
        // stays is the resolution of the evidence r (`ConfirmationLatencyLaw`):
        // E[s_P; accepted] = ∫ (accepted − F(t)) dt up to the last step
        // moves by at most r times that step's time, published beside the
        // two ends (`PostDelay::widened`).
        let widened = clock.resolution()?[0] * post_last;
        let post = PostDelay {
            seconds: (if fixed { early } else { 0.0 }, late),
            widened,
            last: post_last,
            never,
        };
        let time_law = &law.time;
        work.charge(time_law.rows.len().saturating_add(1)
            .saturating_mul(time_law.decays.len().saturating_add(1)))?;
        reserve_solver_items::<FirstReviewMeasure>(work, law.events.len())?;
        let row_coefficients = law.events.iter().zip(&time_law.rows)
            .filter(|(event, _)| event.probability > 0.0)
            .map(|(_, row)| row.coefficients.len())
            .sum::<usize>();
        reserve_solver_items::<f64>(
            work,
            time_law.decays.len().saturating_add(time_law.excitation.len())
                .saturating_add(row_coefficients),
        )?;
        let review_rows = law.events.iter().zip(&time_law.rows)
            .filter(|(event, _)| event.probability > 0.0)
            .map(|(event, row)| FirstReviewMeasure {
                    probability: event.probability,
                    support_upper_seconds: event.support_upper_seconds,
                    time_row: row.clone(),
                })
            .collect::<Vec<_>>();
        let first_review_time = FirstReviewTimeLaw {
            rate: time_law.rate,
            excitation: time_law.excitation.clone(),
            decays: time_law.decays.clone(),
            normalization: time_law.normalization,
            rows: review_rows,
        };
        let mut cycle = ReferenceCycle {
            side,
            first_review_time,
            receipt_thinning: clock.thinning()?[0],
            receipt_resolution: clock.resolution()?[0],
            rows,
            post,
            split_fee_width: fees.width(),
            unanswered: cancel.flight.alive,
            cancel_resolution: clock.resolution()?[1],
            rejection: RejectionLaw {
                share: support.share,
                clock: rejection_clock,
                tail: ((total - below_receipts).max(0.0), last_receipt, tail_mean),
                fixed,
                margin: margins.iter().sum(),
            },
            // The quote's review support, used to size the published value
            // calendar.
            review_seconds: law
                .events
                .iter()
                .map(|row| row.support_upper_seconds)
                .fold(0.0, f64::max),
            truncated: Vec::new(),
        };
        // The truncation (#660's finite-horizon values) at the support's
        // lower share ρ_c with acceptance and service multiplied, and every
        // joint law of `rows` within its error (`truncated_cycle` (8)): the
        // rejections' receipts only for a point share.
        let live = 1.0 - support.share.lower;
        let rejected = if fixed {
            clock.closed_post_refusals()?
        } else {
            &[]
        };
        let joint = support.share.upper + support.share.lower;
        let months = solved.calendar.len() - 1;
        if months > 0 {
            // P(the order is touched by s), `TruncationError` (5): its first
            // lot's cycle has ended by s, filled (a trade reached the order's
            // position) or by a change of its own touch. That is the Keep
            // law of the lot at queue + 1 truncated at s. An end requires
            // a physical event, so the first-event CDF upper bound also
            // bounds this union without using the fitted calendar error.
            // For a time between nodes use the later node's bound.
            let calendar = table
                .calendar
                .as_ref()
                .ok_or("Unknown: the reference's queue continuation holds no calendar tables")?;
            work.charge(months)?;
            reserve_solver_items::<f64>(work, months + 1)?;
            let mut nodes = vec![0.0_f64];
            for g in 1..=months {
                nodes.push(calendar.first_event.get(g - 1).map_or(1.0, |node| node.cdf_upper));
            }
            let touch = |seconds: f64| -> f64 {
                let g = solved.calendar.partition_point(|&node| node < seconds);
                nodes.get(g).copied().unwrap_or(1.0)
            };
            let (answers, never) = clock.post_answer_upper_masses(live)?;
            let steps: Vec<(f64, f64, f64)> = answers
                .into_iter()
                .map(|(seconds, mass)| (seconds, mass, touch(seconds)))
                .collect();
            let post_touch = PostTouch {
                steps,
                never,
                calendar: solved.calendar.clone(),
                nodes,
            };
            // Per node, the mass of the rows whose time bucket starts before
            // it: the step's first event cannot have come by then on any
            // other row.
            let started: Vec<f64> = solved
                .calendar
                .iter()
                .map(|&v| {
                    law.events
                        .iter()
                        .zip(&law.time.rows)
                        .filter(|(_, row)| row.lower_seconds < v)
                        .map(|(event, _)| event.probability)
                        .sum::<f64>()
                        .min(1.0)
                })
                .collect();
            cycle.truncated = truncated_cycle(
                &solved,
                table,
                &clock,
                queue,
                lots,
                live,
                joint,
                edge,
                s * u,
                &margins,
                &post_touch,
                rejected,
                &started,
                work,
            )?;
            for cut in &mut cycle.truncated {
                cut.error.money += lots as f64 * cycle.split_fee_width;
            }
        }
        let cycle = std::sync::Arc::new(cycle);
        if let Some(held) = held {
            held.remember(key, &cycle, work);
        }
        Ok(cycle)
    }
}

/// The Post's answer delay against the first event that touches its order
/// (`TruncationError` 5): the accepted Post answer law's steps (s, ΔF) with
/// the probability that the order is touched by s (its first lot filled,
/// or its own touch changed: the Keep law of that lot by s), the accepted
/// share never answered, and the same probability at each calendar node.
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
        let (v, at_v) = (
            *self.calendar.get(g).ok_or("post touch lost its node")?,
            *self.nodes.get(g).ok_or("post touch lost its node")?,
        );
        let mut later = Interval::point(self.never);
        let mut upper = at_v;
        let mut resolved_touch = Interval::point(0.0);
        let mut tail_touch = None;
        for &(time, mass, touch) in self.steps.iter().rev() {
            if time < v {
                tail_touch.get_or_insert(at_v.min(later.upper));
                upper = upper.min(Interval::point(touch).add(later)?.upper);
                resolved_touch = resolved_touch.add(Interval::point(touch.min(mass)))?;
            }
            later = later.add(Interval::point(mass))?;
        }
        let tail_touch = tail_touch.unwrap_or_else(|| at_v.min(later.upper));
        let by_bucket = resolved_touch.add(Interval::point(tail_touch))?.upper;
        Ok(upper.min(later.upper).min(by_bucket))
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

/// The work of one `cancel_flight`: the windows of every front position,
/// then each answer mass and breakpoint of its two integrals against them.
fn flight_work(answers: usize, windows: usize, count: usize) -> usize {
    (count + 2).saturating_mul(3 * windows).saturating_add(
        (answers + windows + 2)
            .saturating_mul(3)
            .saturating_mul((count + 2).saturating_mul(8)),
    )
}

/// The work of one `FlightMoment::of`: every answer mass against every
/// window, for every front position.
fn moment_work(answers: usize, windows: usize, count: usize) -> usize {
    (count + 2)
        .saturating_mul(windows)
        .saturating_mul(answers.saturating_mul(8).saturating_add(3))
}

/// The Cancel flight of a receding or improving end, θ seconds after the
/// change (`truncated_cycle`, `cycle_branch`), per front position i = 0..=L
/// (+1 a zero; position 0 is filled): the fills K and their price change
/// K^C mixed over the answers by θ (`answered`), the same at θ for the mass
/// still unanswered (`open`), and ∫_0^θ alive(s) K_s(i) ds (`occupied`).
/// `later`, `later_mark` and `remaining` are the same flight carried on to
/// its answer: K and K^C mixed over the answers after θ (and the unanswered
/// share at the last window), and ∫_θ^{last answer} alive K. The times of
/// its ends: `answered_seconds`, Σ over the answers a ≤ θ of their mass
/// × a × K_a(i) (an order answered with i lots filled ends at a; one
/// whose every lot filled before the answer ends at the answer too, its
/// Cancel an open obligation until then). K is linear
/// between the published windows and held at the last one past it.
///
/// The answer law is read as an expectation over the answer time
/// (`ConfirmationLatencyLaw`, its second kind of read): each retained
/// point's mass (`answers`) counts as answered by θ when its point's time
/// is (the published step law), and is read at its own mean time, where a
/// function linear over the mass's support has its exact expectation.
/// What the reads leave open is `FlightMoment`.
struct Flight {
    answered: Vec<f64>,
    answered_mark: Vec<f64>,
    open: Vec<f64>,
    open_mark: Vec<f64>,
    occupied: Vec<f64>,
    alive: f64,
    later: Vec<f64>,
    later_mark: Vec<f64>,
    remaining: Vec<f64>,
    /// |K^C|⁺ mixed as `answered_mark`, `open_mark`, `later_mark` (zero
    /// where the |·|⁺ tables are not asked for).
    answered_abs: Vec<f64>,
    open_abs: Vec<f64>,
    later_abs: Vec<f64>,
    answered_seconds: Vec<f64>,
    /// K and K^C at θ themselves.
    window: Vec<f64>,
    window_mark: Vec<f64>,
}

struct SettledCancel {
    flight: Flight,
    moment: FlightMoment,
}

/// The settled reference Cancel law is independent of price and inventory.
/// A change of continuation or of the response clock invalidates its reads.
pub(crate) struct ReferenceCancelFlights {
    continuation: std::sync::Weak<QueueContinuationLaw>,
    answers: Vec<super::model::AnswerMass>,
    last_knot: u64,
    bytes: usize,
    flights: Vec<(usize, std::sync::Arc<SettledCancel>)>,
}

impl ReferenceCancelFlights {
    pub(crate) fn retained_bytes(&self) -> usize {
        self.bytes.saturating_add(self.flights.capacity()
            .saturating_mul(std::mem::size_of::<(usize, std::sync::Arc<SettledCancel>)>()))
    }

    #[allow(clippy::too_many_arguments)]
    fn read(
        slot: &mut Option<Self>,
        continuation: &std::sync::Arc<QueueContinuationLaw>,
        side: usize,
        answers: Vec<super::model::AnswerMass>,
        last_knot: f64,
        settled: f64,
        count: usize,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<SettledCancel>> {
        const MAX_BYTES: usize = 128 * 1024;
        work.charge(answers.len().max(1))?;
        let identity = std::sync::Arc::downgrade(continuation);
        if slot.as_ref().is_none_or(|held| {
            !held.continuation.ptr_eq(&identity) || held.last_knot != last_knot.to_bits()
                || held.answers != answers
        }) {
            *slot = None;
        }
        if let Some(flight) = slot.as_ref().and_then(|held| {
            held.flights.binary_search_by_key(&count, |entry| entry.0).ok()
                .map(|index| &held.flights[index].1)
        }) {
            return Ok(flight.clone());
        }
        let windows = &continuation.windows;
        work.charge(flight_work(answers.len(), windows.len(), count)
            .saturating_add(moment_work(answers.len(), windows.len(), count)))?;
        reserve_solver_items::<f64>(work, (count + 2).saturating_mul(22 + 3 * windows.len()))?;
        let table = &continuation.sides[side];
        let flight = std::sync::Arc::new(SettledCancel {
            flight: cancel_flight(table, windows, &answers, last_knot, count, settled, false)?,
            moment: FlightMoment::of(table, windows, &answers, count)?,
        });
        let answer_bytes = answers.capacity().saturating_mul(std::mem::size_of::<super::model::AnswerMass>());
        // The flight and its moment bounds own eighteen vectors of count + 2 elements.
        let flight_bytes = (count + 2).saturating_mul(18 * std::mem::size_of::<f64>())
            .saturating_add(std::mem::size_of::<SettledCancel>() + 4 * std::mem::size_of::<usize>());
        let retained_bytes = slot.as_ref().map_or(answer_bytes, |held| held.bytes);
        if retained_bytes.saturating_add(flight_bytes) <= MAX_BYTES {
            let held = slot.get_or_insert_with(|| Self {
                continuation: identity,
                answers,
                last_knot: last_knot.to_bits(),
                bytes: answer_bytes,
                flights: Vec::new(),
            });
            if work.reserve_memory(std::mem::size_of::<(usize, std::sync::Arc<SettledCancel>)>()).is_ok()
                && held.flights.try_reserve_exact(1).is_ok()
            {
                let index = held.flights.partition_point(|entry| entry.0 < count);
                held.flights.insert(index, (count, flight.clone()));
                held.bytes += flight_bytes;
            }
        }
        Ok(flight)
    }
}

/// (K, K^C, |K^C|⁺) of the front position i at each published window
/// (zero at the first, time zero; all zero for position 0's K^C, its K
/// one): the nodes of the flight's reads, linear between them.
fn flight_windows(
    table: &QueueContinuation,
    windows: &[f64],
    i: usize,
    absolute: bool,
) -> Result<Vec<(f64, f64, f64)>> {
    let mut values = Vec::with_capacity(windows.len());
    values.push((0.0, 0.0, 0.0));
    for node in 1..windows.len() {
        let (k, k_mark) = table.window(node, i as i64)?;
        values.push((
            k,
            k_mark,
            if absolute {
                table.window_abs(node, i as i64)?
            } else {
                0.0
            },
        ));
    }
    Ok(values)
}

/// The most the reads of a Cancel flight carried to its answer are off for
/// the thinning of the answer law, per front position i = 0..=L (+1 a
/// zero), the flight read at the masses' means (`cancel_flight`):
/// - `fills`, `mark`: E[K_T(i)] and E[K^C_T(i)] over the answer time T. K
///   is linear between the published windows, so a mass whose support
///   holds no window is read exactly; a window w inside it, where the
///   slope changes by Δ, adds at most |Δ|·(E[(T − w)⁺] − (c − w)⁺), within
///   `AnswerMass::hinge_gap`.
/// - `seconds`: E[T·K_T(i)], the ends' time moment. Its second derivative
///   between windows is twice K's slope there, and its slope changes by
///   w·Δ at a window (`AnswerMass::curvature_gap`, or ½·sup|g″|·s² where
///   that is less).
/// - `occupied`: E[∫_0^T K_s(i) ds], the lot's time at the front: second
///   derivative K's slope, no kink at a window.
/// Position 0 (K = 1, the answer time itself) is exact: the means are the
/// full law's. A flight cut at θ before its answer also counts the mass
/// whose retained time is past θ as unanswered there; that is a read of
/// the step law, within its `thinning`, and no part of this.
#[derive(Debug, Clone, Default, PartialEq)]
struct FlightMoment {
    fills: Vec<f64>,
    mark: Vec<f64>,
    seconds: Vec<f64>,
    occupied: Vec<f64>,
}

impl FlightMoment {
    fn exact(count: usize) -> Self {
        Self {
            fills: vec![0.0; count + 2],
            mark: vec![0.0; count + 2],
            seconds: vec![0.0; count + 2],
            occupied: vec![0.0; count + 2],
        }
    }

    fn of(
        table: &QueueContinuation,
        windows: &[f64],
        answers: &[super::model::AnswerMass],
        count: usize,
    ) -> Result<Self> {
        let mut moment = Self::exact(count);
        let last = windows.len() - 1;
        if last == 0 {
            return Ok(moment);
        }
        for i in 1..=count {
            let values = flight_windows(table, windows, i, false)?;
            // Slope of piece [w_j, w_{j+1}], zero past the last window.
            let slope = |j: usize, pick: fn(&(f64, f64, f64)) -> f64| {
                if j >= last {
                    0.0
                } else {
                    (pick(&values[j + 1]) - pick(&values[j])) / (windows[j + 1] - windows[j])
                }
            };
            let (k, mark): (fn(&(f64, f64, f64)) -> f64, fn(&(f64, f64, f64)) -> f64) =
                (|value| value.0, |value| value.1);
            let steepest = (0..last).map(|j| slope(j, k).abs()).fold(0.0, f64::max);
            for answer in answers {
                let (mut fills, mut marks, mut kinks, mut seconds, mut occupied) =
                    (0.0, 0.0, 0.0, 0.0, 0.0);
                for j in 1..=last {
                    let gap = answer.hinge_gap(windows[j]);
                    if gap > 0.0 {
                        let change = (slope(j, k) - slope(j - 1, k)).abs();
                        fills += change * gap;
                        marks += (slope(j, mark) - slope(j - 1, mark)).abs() * gap;
                        kinks += windows[j] * change * gap;
                    }
                }
                for j in 0..last {
                    let curved =
                        slope(j, k).abs() * answer.curvature_gap(windows[j], windows[j + 1]);
                    seconds += 2.0 * curved;
                    occupied += curved;
                }
                let whole = 0.5 * steepest * answer.variance;
                moment.fills[i] += answer.mass * fills;
                moment.mark[i] += answer.mass * marks;
                moment.seconds[i] += answer.mass * (seconds.min(2.0 * whole) + kinks);
                moment.occupied[i] += answer.mass * occupied.min(whole);
            }
        }
        Ok(moment)
    }
}

/// `answers`: the masses of the Cancel's answer law from its sending
/// (`CommandClock::cancel_answers`); `end`: the last step of any in-flight
/// answer law, to which `remaining` runs.
fn cancel_flight(
    table: &QueueContinuation,
    windows: &[f64],
    answers: &[super::model::AnswerMass],
    end: f64,
    count: usize,
    theta: f64,
    absolute: bool,
) -> Result<Flight> {
    let last = windows.len() - 1;
    // (K, K^C, |K^C|⁺) of the front position i at flight time θ: linear
    // between the published windows, the last one past them; position 0 is
    // filled.
    let nodes: Vec<Vec<(f64, f64, f64)>> = (0..=count)
        .map(|i| {
            if i == 0 {
                Ok(Vec::new())
            } else {
                flight_windows(table, windows, i, absolute)
            }
        })
        .collect::<Result<_>>()?;
    let window3 = |i: usize, theta: f64| -> (f64, f64, f64) {
        if i == 0 {
            return (1.0, 0.0, 0.0);
        }
        if last == 0 || theta <= 0.0 {
            return (0.0, 0.0, 0.0);
        }
        if theta >= windows[last] {
            return nodes[i][last];
        }
        let at = windows.partition_point(|&window| window <= theta) - 1;
        let (low, high) = (nodes[i][at], nodes[i][at + 1]);
        let share = (theta - windows[at]) / (windows[at + 1] - windows[at]);
        (
            low.0 + share * (high.0 - low.0),
            low.1 + share * (high.1 - low.1),
            low.2 + share * (high.2 - low.2),
        )
    };
    let window = |i: usize, theta: f64| -> f64 { window3(i, theta).0 };
    // Answered by θ on the published step law: the masses whose retained
    // time is at or before it.
    let by = |answer: &&super::model::AnswerMass| answer.seconds <= theta;
    let alive_at = (1.0
        - answers
            .iter()
            .filter(by)
            .map(|answer| answer.mass)
            .sum::<f64>())
    .max(0.0);
    let mut flight = Flight {
        answered: vec![0.0; count + 2],
        answered_mark: vec![0.0; count + 2],
        open: vec![0.0; count + 2],
        open_mark: vec![0.0; count + 2],
        occupied: vec![0.0; count + 2],
        alive: alive_at,
        later: vec![0.0; count + 2],
        later_mark: vec![0.0; count + 2],
        remaining: vec![0.0; count + 2],
        answered_abs: vec![0.0; count + 2],
        open_abs: vec![0.0; count + 2],
        later_abs: vec![0.0; count + 2],
        answered_seconds: vec![0.0; count + 2],
        window: vec![0.0; count + 2],
        window_mark: vec![0.0; count + 2],
    };
    for answer in answers.iter().filter(by) {
        for i in 0..=count {
            let (k, k_mark, k_abs) = window3(i, answer.mean_seconds);
            flight.answered[i] += answer.mass * k;
            flight.answered_mark[i] += answer.mass * k_mark;
            flight.answered_abs[i] += answer.mass * k_abs;
            flight.answered_seconds[i] += answer.mass * answer.mean_seconds * k;
        }
    }
    for i in 0..=count {
        let (k, k_mark, k_abs) = window3(i, theta);
        flight.open[i] = flight.alive * k;
        flight.open_mark[i] = flight.alive * k_mark;
        flight.open_abs[i] = flight.alive * k_abs;
        flight.window[i] = k;
        flight.window_mark[i] = k_mark;
    }
    let mut unanswered = flight.alive;
    for answer in answers.iter().filter(|answer| !by(answer)) {
        unanswered = (unanswered - answer.mass).max(0.0);
        for i in 0..=count {
            let (k, k_mark, k_abs) = window3(i, answer.mean_seconds);
            flight.later[i] += answer.mass * k;
            flight.later_mark[i] += answer.mass * k_mark;
            flight.later_abs[i] += answer.mass * k_abs;
        }
    }
    for i in 0..=count {
        let (k, k_mark, k_abs) = window3(i, f64::INFINITY);
        flight.later[i] += unanswered * k;
        flight.later_mark[i] += unanswered * k_mark;
        flight.later_abs[i] += unanswered * k_abs;
    }
    // ∫ alive·K over [from, to]: the survival starts at `start` and steps
    // down by each of `steps` (time, mass) at its time (the mass's mean,
    // within the interval), K linear between the windows.
    let integral =
        |from: f64, to: f64, start: f64, steps: &mut Vec<(f64, f64)>, into: &mut [f64]| {
            if !(to > from) {
                return;
            }
            steps.sort_by(|left, right| left.0.total_cmp(&right.0));
            let mut breaks: Vec<f64> = windows
                .iter()
                .copied()
                .filter(|&point| point > from && point < to)
                .collect();
            breaks.extend(
                steps
                    .iter()
                    .map(|step| step.0)
                    .filter(|&point| point > from && point < to),
            );
            breaks.push(from);
            breaks.push(to);
            breaks.sort_by(f64::total_cmp);
            breaks.dedup();
            let (mut live, mut next) = (start, 0);
            for pair in breaks.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                while next < steps.len() && steps[next].0 <= a {
                    live = (live - steps[next].1).max(0.0);
                    next += 1;
                }
                let weight = live * (b - a) / 2.0;
                for (i, slot) in into.iter_mut().enumerate().take(count + 1) {
                    *slot += weight * (window(i, a) + window(i, b));
                }
            }
        };
    let end = end.max(theta);
    let mut after: Vec<(f64, f64)> = answers
        .iter()
        .filter(|answer| !by(answer))
        .map(|answer| (answer.mean_seconds.clamp(theta, end), answer.mass))
        .collect();
    integral(theta, end, flight.alive, &mut after, &mut flight.remaining);
    let mut before: Vec<(f64, f64)> = answers
        .iter()
        .filter(by)
        .map(|answer| (answer.mean_seconds.min(theta), answer.mass))
        .collect();
    integral(0.0, theta, 1.0, &mut before, &mut flight.occupied);
    Ok(flight)
}

/// `TruncationError` term (4), the receding own-side change inside the
/// terminal Cancel flight of a Keep order. The computed law reads the Keep
/// tables, which end the order at a receding change; the order in flight
/// goes on filling until its Cancel is answered. The two laws are one law
/// on every path without a receding change inside the flight, so their
/// total variation is at most those paths' probability, however many lots
/// such a path still fills (it moves that probability once, between entries
/// of the law, not once per lot): the Keep tables' receded mass at the
/// flight's end `later` less the `answered` share of the one at its start
/// `at`, and the reads' error on both.
fn terminal_flight_gap(later: f64, at: f64, answered: f64, read_error: f64) -> f64 {
    (later - answered * at).max(0.0) + 2.0 * answered * read_error
}

/// `TruncationError` term (5b), the rejections' receipts. The published
/// receipts' law is ρ·R, the rejection share times the resolution clock R
/// (`ConfirmationLatencyLaw::rejected`), and the full samples' is ρ·R of
/// the unthinned clock: their distance is ρ times R's discretization, not
/// R's discretization itself.
fn receipts_gap(discretization: f64, share: f64) -> f64 {
    discretization * share.clamp(0.0, 1.0)
}

/// `TruncationError` term (8) at a node v: of the mass `joint` = ρ̄ + ρ_c
/// the joint law of acceptance and service may move between the accepted
/// rows and the rejected branch, what the laws read at v can differ by.
/// Moving m_r from row r to the rejected branch changes the law at v by
/// m_r times the distance of the row's law at v and the rejected branch's.
/// Both sit in the initial entry (the order unfilled and running) until
/// they leave it: the row with its first event, which cannot come before
/// its time bucket starts, the rejected branch with its receipt, come by v
/// with probability `received` (the receipts' CDF F_rej(v)). So that
/// distance is at most max(1[the bucket starts before v], F_rej(v)), and
/// with m_r ≤ π_r and Σ m_r ≤ joint the sum is at most
/// min(joint, Π(v)) + joint·F_rej(v), Π(v) = `started` the mass of the rows
/// whose bucket starts before v. It is zero as v → 0 and `joint` once
/// every row has started or every receipt has come.
fn joint_moved(joint: f64, started: f64, received: f64) -> f64 {
    joint.min(joint.min(started) + joint * received.clamp(0.0, 1.0))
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
/// filling by the Keep tables at v + s for each answer step s (their
/// interpolant between nodes, the last node past it), its never-answered
/// share by the whole Keep law (the tables' limit). An order whose Cancel is already in flight at v gets no
/// new request and goes on filling by the windows until its answer. Lots
/// fill in queue order, so the inventory after the flight follows from the
/// lots' fill probabilities. A receding change inside the terminal flight
/// of a Keep order stops its fills (the Keep law's own end), where the
/// order would rest at the front, and the seconds of the never-answered
/// share are counted to the last answer step only: both within
/// `TruncationError` 3 and 4.
#[allow(clippy::too_many_arguments)]
fn truncated_cycle(
    solved: &QueueContinuationLaw,
    table: &QueueContinuation,
    clock: &super::fill::CommandClock<'_>,
    queue: i64,
    lots: i64,
    live: f64,
    joint: f64,
    edge: f64,
    money_per_tick: f64,
    margins: &[f64],
    post_touch: &PostTouch,
    rejected: &[super::model::ConfirmationLatencyPoint],
    started: &[f64],
    work: &mut dyn SolverWork,
) -> Result<Vec<CycleTruncation>> {
    let months = solved.calendar.len() - 1;
    if months == 0 {
        return Ok(Vec::new());
    }
    let count = usize::try_from(lots).map_err(|_| "reference cycle quantity overflow")?;
    // Per node g, each cell h ≤ g booked twice (right and left end): the
    // cells settled before it together, the others (those within the
    // flights' settling time of the node) each change of each lot j over
    // the flight's fills i ≤ L − j.
    work.charge(
        months
            .saturating_mul(months + 1)
            .saturating_mul(count + 2)
            .saturating_mul(8)
            .saturating_add(
                months
                    .saturating_mul((count + 2).saturating_mul(count + 2))
                    .saturating_mul(16),
            ),
    )?;
    reserve_solver_items::<f64>(
        work,
        (months + 1).saturating_mul(count + 1).saturating_mul(8),
    )?;
    let alive = |seconds: f64| {
        clock
            .standing(super::fill::Life::Cancelling, 0.0, seconds)
            .map(|node| node.live)
    };
    let knots = clock.in_flight_knots()?;
    let windows = &solved.windows;
    let last = windows.len() - 1;
    // The flights read the Cancel's answer masses at their means
    // (`cancel_flight`); what that leaves open of the law's thinning is one
    // bound for every flight (`FlightMoment`, term (3) below).
    let cancel_answers = clock.cancel_answers()?;
    let last_knot = knots.last().copied().unwrap_or(0.0);
    work.charge(moment_work(cancel_answers.len(), windows.len(), count))?;
    reserve_solver_items::<f64>(work, (count + 2).saturating_mul(4))?;
    let moment = FlightMoment::of(table, windows, &cancel_answers, count)?;
    let flight = |theta: f64| {
        cancel_flight(
            table,
            windows,
            &cancel_answers,
            last_knot,
            count,
            theta,
            true,
        )
    };
    let mut flights: std::collections::HashMap<u64, std::rc::Rc<Flight>> =
        std::collections::HashMap::new();
    // A flight reads the windows at every answer mass and breakpoint for
    // every front position.
    let flight_work = flight_work(cancel_answers.len(), windows.len(), count);
    // Past every answer step and in-flight window (θ_s) a flight differs
    // only in the never-answered share's holding, which grows by
    // `slope[i]` = never · K_i(last window) per second (front position i):
    // the flights are read at most at θ_s, the rest by that slope.
    let settled_at = knots.last().copied().unwrap_or(0.0).max(windows[last]);
    let mut flight_at = |theta: f64, work: &mut dyn SolverWork| -> Result<std::rc::Rc<Flight>> {
        if let Some(found) = flights.get(&theta.to_bits()) {
            return Ok(std::rc::Rc::clone(found));
        }
        work.charge(flight_work)?;
        reserve_solver_items::<f64>(work, (count + 2).saturating_mul(14 + 3 * windows.len()))?;
        let made = std::rc::Rc::new(flight(theta)?);
        flights.insert(theta.to_bits(), std::rc::Rc::clone(&made));
        Ok(made)
    };
    let slope: Vec<f64> = {
        let settled = flight_at(settled_at, work)?;
        (0..count + 2)
            .map(|i| {
                Ok(settled.alive
                    * if i == 0 {
                        1.0
                    } else if i > count || last == 0 {
                        0.0
                    } else {
                        table.window(last, i as i64)?.0
                    })
            })
            .collect::<Result<_>>()?
    };
    // The Keep tables at every node and lot, lot 0 filled, with the most
    // each errs by there (`CalendarTables::enclosed`). Entry k is the
    // order's k-th lot at x_k = queue + k; entry 0 is the order with nothing
    // to fill (all zero), not the lot ahead at x = queue.
    let calendar = table
        .calendar
        .as_ref()
        .ok_or("Unknown: the reference's queue continuation holds no calendar tables")?;
    if calendar.seconds().len() != months {
        return Err("queue continuation calendar tables do not match its nodes".into());
    }
    work.charge(
        (months + 1)
            .saturating_mul(count + 1)
            .saturating_mul(4 * CAL_KINDS),
    )?;
    reserve_solver_items::<CalendarLot>(
        work,
        (months + 4).saturating_mul(count + 1).saturating_mul(2),
    )?;
    let mut keep: Vec<Vec<CalendarLot>> = Vec::with_capacity(months + 1);
    let mut errors: Vec<Vec<CalendarLot>> = Vec::with_capacity(months + 1);
    for node in 0..=months {
        let (mut values, mut bounds) = (
            vec![CalendarLot::default(); count + 1],
            vec![CalendarLot::default(); count + 1],
        );
        for k in 1..=count {
            let (value, error) = calendar.enclosed(node, queue + k as i64)?;
            (values[k], bounds[k]) = (CalendarLot::of(&value), CalendarLot::of(&error));
        }
        keep.push(values);
        errors.push(bounds);
    }
    // Each lot's whole Keep law (v = ∞, the same time law and removal),
    // for the share never answered, the most it errs by, and the most a
    // read of the lot at any time errs by.
    let mut whole = vec![CalendarLot::default(); count + 1];
    let mut whole_errors = vec![CalendarLot::default(); count + 1];
    let mut read_errors = vec![CalendarLot::default(); count + 1];
    // The proved parts of the same errors, for `TruncationError::empirical_mass`.
    let mut proved_nodes: Vec<Vec<CalendarLot>> =
        vec![vec![CalendarLot::default(); count + 1]; months + 1];
    let mut proved_whole = vec![CalendarLot::default(); count + 1];
    let mut proved_reads = vec![CalendarLot::default(); count + 1];
    for k in 1..=count {
        let x = queue + k as i64;
        let (error, limit_error) = calendar.error(x)?;
        (whole[k], whole_errors[k], read_errors[k]) = (
            CalendarLot::of(&calendar.limit(x)?),
            CalendarLot::of(&limit_error),
            CalendarLot::of(&error),
        );
        let (error, limit_error) = calendar.proved(x)?;
        (proved_whole[k], proved_reads[k]) =
            (CalendarLot::of(&limit_error), CalendarLot::of(&error));
        for (node, lots) in proved_nodes.iter_mut().enumerate() {
            lots[k] = CalendarLot::of(&calendar.enclosed_proved(node, x)?.1);
        }
    }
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
    let holding_search = 2 * (1 + months.ilog2() as usize);
    // The terminal flight of a Keep order reads the Keep tables once per
    // node and lot, mixed over the answer steps (each step's interpolation
    // weights gathered on the nodes first).
    work.charge(
        months.saturating_mul(
            (answers.len() + 1)
                .saturating_mul(calendar.grid.order + 1 + holding_search)
                .saturating_add((count + 1).saturating_mul(months).saturating_mul(CAL_KINDS)),
        ),
    )?;
    reserve_solver_items::<f64>(work, months)?;
    let mut node_weights = vec![0.0_f64; months];
    // A bound on the money any state of the cycle can still add, as an
    // absolute value (`TruncationError`): from a state, the expected
    // |money| of the rest of the cycle is at most its tables' values there
    // (each a conditional expectation from that state): every lot's edge,
    // plus the price changes of the whole Keep law to its fill or receding
    // end (|C|⁺, |C_R|⁺ of the calendar's limit, with what they err by) and
    // of the Cancel flight after it (|K^C|⁺ at the front, the longest
    // window), over every position the cycle reads.
    let deepest = queue + lots;
    work.charge(
        usize::try_from(deepest)
            .unwrap_or(usize::MAX)
            .saturating_mul(2),
    )?;
    let (mut abs_keep, mut abs_flight) = (0.0_f64, 0.0_f64);
    for x in 1..=deepest {
        let (limit, (_, limit_error)) = (calendar.limit(x)?, calendar.error(x)?);
        abs_keep = abs_keep.max(
            limit[CAL_ABS_MARK]
                + limit[CAL_ABS_RECEDE_MARK]
                + limit_error[CAL_ABS_MARK]
                + limit_error[CAL_ABS_RECEDE_MARK],
        );
    }
    if last > 0 {
        for i in 1..=lots {
            abs_flight = abs_flight.max(table.window_abs(last, i)?);
        }
    }
    let tails = table.removal_bound;
    let state_money = count as f64
        * ((edge.abs() + money_per_tick.abs() * (abs_keep + abs_flight)) * (1.0 + tails));
    // The reading error of the calendar tables (`TruncationError` 2): each
    // table at node g and lot k within `errors` (the collocation's error
    // estimate, empirical: the removal mixtures' tails and the quadratures'
    // left-out mass inside it). Σ over the lots of a node's errors of one
    // field:
    let summed =
        |node: usize, field: fn(&CalendarLot) -> f64| errors[node].iter().map(field).sum::<f64>();
    let whole_error = |field: fn(&CalendarLot) -> f64| whole_errors.iter().map(field).sum::<f64>();
    // A Keep read at a time between nodes (`keep_at`) errs by at most the
    // lot's fill bound over all times.
    let fill_interpolation = read_errors.iter().map(|lot| lot.fill).sum::<f64>();
    // The Cancel answer law's discretization (`ConfirmationLatencyLaw`): every
    // read of the flight's answered share errs by at most it.
    let discretization = clock.discretization()?;
    let resolution = clock.resolution()?;
    let rejected_discretization = clock.post_rejected_discretization()?;
    // The share of Cancels still unanswered at the last published window:
    // their fills after it are left out of the flights.
    let unanswered_at_last = if last == 0 {
        1.0
    } else {
        alive(windows[last])?
    };
    let whole_rest = whole
        .iter()
        .map(|lot| lot.rest_seconds.abs())
        .fold(0.0, f64::max);
    // A terminal flight's seconds, at most: to the Cancel law's last answer
    // step, and for a never-answered Cancel the Keep law's whole holding.
    // Past the last published receipt the settlement clock's unrolled
    // remainder (within `rejected_discretization`) is received by the
    // clock's tail bound on average (#409 M4): the horizon of that error.
    let rejection_last = match rejected.last() {
        Some(point) => point.seconds.max(clock.post_answer_tail_seconds()?),
        None => 0.0,
    };
    let order_seconds =
        (knots.last().copied().unwrap_or(0.0) + never * whole_rest).max(rejection_last);
    let mut truncated = Vec::with_capacity(months);
    work.charge(rejected.len().saturating_add(months))?;
    let rejection = 1.0 - live;
    let margin_total: f64 = margins.iter().sum();
    let mut previous_rejected = 0.0;
    let rejection_seconds: f64 = rejected
        .iter()
        .map(|point| {
            let mass = point.point.min(rejection);
            let seconds = (mass - previous_rejected) * point.seconds;
            previous_rejected = mass;
            seconds
        })
        .sum();
    // The receipts' law is the rejection share times the clock R
    // (`ConfirmationLatencyLaw::rejected`): its largest value is that share.
    let receipts_share = rejected
        .last()
        .map_or(0.0, |point| point.point)
        .max(rejection)
        .min(1.0);
    let mut rejected = rejected.iter().peekable();
    let (mut answered, mut holding, mut from) = (0.0, 0.0, 0.0);
    let mut full_fill_integral = 0.0;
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
            seconds: v,
            running: vec![0.0; count + 1],
            unanswered_rejection,
            ended: vec![0.0; count + 1],
            ended_seconds: vec![0.0; count + 1],
            profit: 0.0,
            requests: 1.0,
            capital_seconds: margin_total * holding,
            holding: vec![0.0; count + 1],
            terminal: vec![0.0; count + 1],
            terminal_profit: 0.0,
            terminal_requests: 0.0,
            terminal_capital_seconds: 0.0,
            terminal_holding: vec![0.0; count + 1],
            filled_lots: 0.0,
            price_moves: 0.0,
            recede_moves: 0.0,
            terminal_filled_lots: 0.0,
            terminal_price_moves: 0.0,
            terminal_order_money: state_money,
            terminal_order_seconds: order_seconds,
            terminal_order_capital_seconds: margin_total * order_seconds,
            ended_error: vec![0.0; count + 1],
            running_error: 0.0,
            error: TruncationError::default(),
        };
        {
            // The cells whose flights have settled by v (booked at their
            // right ends), then each later cell.
            let settled_cells = (1..=g)
                .take_while(|&h| v - solved.calendar[h] > settled_at)
                .count();
            let change = |h: usize, j: usize| {
                live * (errors[h][j].improve
                    + errors[h][j].recede
                    + errors[h][j + 1].improve
                    + errors[h][j + 1].recede)
            };
            let mut reaching = 0.0_f64;
            for k in 0..=count {
                if k < count {
                    reaching += change(settled_cells, k)
                        + (settled_cells + 1..=g)
                            .map(|h| change(h, k) + change(h - 1, k))
                            .sum::<f64>();
                }
                cut.ended_error[k] = reaching
                    + if k == count {
                        live * errors[g][count].fill
                    } else {
                        0.0
                    };
            }
            cut.running_error = cut.ended_error.iter().sum();
        }
        cut.ended[0] += answered;
        cut.ended_seconds[0] = holding - v * unanswered_rejection;
        cut.running[0] += unanswered_rejection;
        cut.holding[0] += holding;
        // On the rejection branch disposal follows the outstanding receipt,
        // without an additional Cancel request or a fill.
        cut.terminal[0] += unanswered_rejection;
        let rejection_tail = (rejection_seconds - holding).max(0.0);
        cut.terminal_holding[0] += rejection_tail;
        cut.terminal_capital_seconds += margin_total * rejection_tail;
        let at = &keep[g];
        let resting = |lot: &CalendarLot, k: usize| {
            if k == 0 {
                0.0
            } else {
                1.0 - lot.fill - lot.improve - lot.recede
            }
        };
        for k in 0..count {
            cut.running[k] += live * (resting(&at[k + 1], k + 1) - resting(&at[k], k));
            cut.holding[k] += live * (at[k + 1].rest_seconds - at[k].rest_seconds);
        }
        cut.ended[count] += live * at[count].fill;
        // Stieltjes integration by parts. Interior quadrature nodes exclude
        // the endpoint; any jump there enters through v * F(v).
        let start = solved.calendar[g - 1];
        let half = (v - start) * 0.5;
        work.charge(
            15usize
                .saturating_mul(calendar.grid.order + 1)
                .saturating_mul(CAL_KINDS),
        )?;
        for (&offset, &weight) in KRONROD_NODES.iter().zip(&KRONROD_WEIGHTS) {
            let middle = start + half;
            let fill = |time| {
                calendar
                    .at(time, queue + lots)
                    .map(|values| values[CAL_FILL])
            };
            let mut sum = fill(middle - half * offset)?;
            if offset != 0.0 {
                sum += fill(middle + half * offset)?;
            }
            full_fill_integral += half * weight * sum;
        }
        cut.ended_seconds[count] += live * (v * at[count].fill - full_fill_integral);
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
        // Keep read past the last node holds that node's value (the whole
        // law bounds the missing fill mass), and a read between nodes
        // errs by at most the lots' fill bound over all times.
        let mut terminal_mass = 0.0_f64;
        let mut terminal_seconds = Interval::point(0.0);
        let (answered_steps, past_steps);
        {
            let mut extra = vec![[0.0_f64; 4]; count + 1];
            // The Keep tables at v + s mixed over the answer steps s: every
            // table is linear in its nodes' values, so the mixture is one
            // read with the steps' weights gathered on the nodes (a step
            // past the last node reads that node).
            node_weights.fill(0.0);
            let (mut answered, mut past) = (0.0_f64, 0.0_f64);
            let mut answered_holding = Interval::point(0.0);
            let initial_holding = calendar.holding_at_time(Interval::point(v))?;
            for &(step, mass) in &answers {
                answered += mass;
                if step > 0.0 {
                    let end = Interval::point(v).add(Interval::point(step))?;
                    let change = calendar.holding_at_time(end)?.sub(initial_holding)?;
                    let change = Interval::new(change.lower.max(0.0), change.upper.min(step))?;
                    answered_holding = answered_holding.add(change.mul(Interval::point(mass))?)?;
                }
                match calendar.reader(v + step) {
                    Some((segment, basis)) => {
                        for (j, &weight) in basis.iter().enumerate() {
                            if segment * calendar.grid.order + j > 0 {
                                node_weights[segment * calendar.grid.order + j - 1] +=
                                    mass * weight;
                            }
                        }
                    }
                    None => {
                        past += mass;
                        node_weights[months - 1] += mass;
                    }
                }
            }
            for j in 1..=count {
                let later = CalendarLot::of(&calendar.mixed(&node_weights, queue + j as i64)?);
                extra[j][0] += later.fill - answered * at[j].fill;
                extra[j][1] += later.mark - answered * at[j].mark;
                extra[j][2] += later.rest_seconds - answered * at[j].rest_seconds;
                // Compare the actual mixed read against the interval for
                // the same discrete answer law's incremental holding.
                let residual = answered_holding.sub(Interval::point(extra[j][2]))?;
                terminal_seconds = terminal_seconds
                    .add(Interval::point(residual.lower.abs().max(residual.upper.abs())))?;
                // |C|⁺ and E^R do not decrease in time, so a step's
                // difference of two reads is negative by at most their
                // errors: the mixture's positive part and those errors
                // bound the steps' positive parts.
                extra[j][3] += (later.abs_mark - answered * at[j].abs_mark).max(0.0)
                    + 2.0 * answered * read_errors[j].abs_mark;
                if j == count {
                    terminal_mass += terminal_flight_gap(
                        later.recede,
                        at[j].recede,
                        answered,
                        read_errors[j].recede,
                    );
                }
                terminal_mass += past * (whole[j].fill - keep[months][j].fill).max(0.0);
            }
            terminal_mass += past * (summed(months, |lot| lot.fill) + whole_error(|lot| lot.fill))
                + (answered - past) * fill_interpolation;
            // The flight's entries also read the node itself: the resting
            // order they start from, and the fills by v taken off the later
            // ones.
            terminal_mass += summed(g, |lot| lot.fill + lot.improve + lot.recede)
                + answered * summed(g, |lot| lot.fill);
            (answered_steps, past_steps) = (answered, past);
            terminal_mass += never
                * ((whole[count].recede - at[count].recede).max(0.0)
                    + whole_errors[count].recede
                    + count as f64 * tails
                    + summed(g, |lot| lot.fill)
                    + whole_error(|lot| lot.fill));
            let mut unanswered_holding = Interval::from_integer(count as i128)
                .mul(Interval::point(tails))?
                .mul(Interval::point(whole_rest))?;
            for lot in errors[g].iter().chain(&whole_errors) {
                unanswered_holding = unanswered_holding.add(Interval::point(lot.rest_seconds))?;
            }
            terminal_seconds = terminal_seconds.add(unanswered_holding.scale(never)?)?;
            for j in 1..=count {
                extra[j][0] += never * (whole[j].fill - at[j].fill).max(0.0);
                extra[j][1] += never * (whole[j].mark - at[j].mark);
                extra[j][2] += never * (whole[j].rest_seconds - at[j].rest_seconds).max(0.0);
                extra[j][3] += never * (whole[j].abs_mark - at[j].abs_mark).max(0.0);
            }
            // An order filled in full inside its terminal flight ends at
            // the Cancel's answer, not at the fill: the Keep tables hold
            // no time for that state, at most the last answer step on the
            // mass whose last lot fills in the flight.
            terminal_seconds = terminal_seconds.add(
                Interval::point(extra[count][0].max(0.0))
                    .scale(knots.last().copied().unwrap_or(0.0))?,
            )?;
            let open = resting(&at[count], count);
            let filled_after = |j: usize| -> f64 {
                if j == 0 {
                    open
                } else if j > count {
                    0.0
                } else {
                    open - resting(&at[j], j) + extra[j][0]
                }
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
                cut.terminal_holding[k] +=
                    live * (extra[k + 1][2] - if k == 0 { 0.0 } else { extra[k][2] });
            }
        }
        // Changes by cell, each followed by its Cancel flight: booked at the
        // cell's right end v_h (the published law), and again at its left
        // end v_{h−1} to bracket that booking (`TruncationError`). A flight
        // of more than θ_s seconds (`settled_at`) is the one at θ_s but for
        // the never-answered share's holding, which is linear in its time:
        // the cells booked that long before v are booked together, by
        // their masses' sum at the flight of θ_s and their first moment in
        // the time past θ_s (`slope`), the others each at its own flight.
        let mut early = cut.clone();
        for (target, left) in [(&mut cut, false), (&mut early, true)] {
            let theta = |h: usize| v - solved.calendar[if left { h - 1 } else { h }];
            // (improved, receded, receded price change, its absolute value)
            // of lot j + 1's change with j filled, in cell h.
            let step = |h: usize, j: usize| -> [f64; 4] {
                let (now, before) = (&keep[h], &keep[h - 1]);
                let of = |lot: fn(&CalendarLot) -> f64| {
                    live * ((lot(&now[j + 1]) - lot(&now[j]))
                        - (lot(&before[j + 1]) - lot(&before[j])))
                };
                [
                    of(|lot| lot.improve),
                    of(|lot| lot.recede),
                    of(|lot| lot.recede_mark),
                    of(|lot| lot.abs_recede_mark),
                ]
            };
            // The masses `[improved, receded, receded_mark, receded_abs]`
            // of changes with j filled, each followed by the flight `flown`.
            let book = |target: &mut CycleTruncation,
                        j: usize,
                        [improved, receded, receded_mark, receded_abs]: [f64; 4],
                        change_seconds: [f64; 2],
                        flown: &Flight| {
                let unfilled_margin: f64 = margins[j + 1..].iter().sum();
                if improved != 0.0 {
                    target.ended[j] += improved * (1.0 - flown.alive);
                    target.ended_seconds[j] += change_seconds[0] * (1.0 - flown.alive)
                        + improved * flown.answered_seconds[0];
                    target.running[j] += improved * flown.alive;
                    target.holding[j] += improved * flown.occupied[0];
                    target.capital_seconds += improved * unfilled_margin * flown.occupied[0];
                    // Its Cancel is already in flight: no new request.
                    target.terminal[j] += improved * flown.alive;
                    target.terminal_holding[j] += improved * flown.remaining[0];
                    target.terminal_capital_seconds +=
                        improved * unfilled_margin * flown.remaining[0];
                }
                if receded != 0.0 || receded_mark != 0.0 || receded_abs != 0.0 {
                    let remaining = count - j;
                    let k_at = |i: usize, table: &[f64]| if i > remaining { 0.0 } else { table[i] };
                    for i in 0..=remaining {
                        // Exactly i filled in the flight: answered by θ
                        // (ended), or still in flight at θ (running, also
                        // with every lot filled: the cycle ends at the
                        // Cancel's answer, an open obligation until then).
                        let answered = k_at(i, &flown.answered) - k_at(i + 1, &flown.answered);
                        let open = k_at(i, &flown.open) - k_at(i + 1, &flown.open);
                        target.ended[j + i] += receded * answered;
                        target.ended_seconds[j + i] += change_seconds[1] * answered
                            + receded
                                * (k_at(i, &flown.answered_seconds)
                                    - k_at(i + 1, &flown.answered_seconds));
                        target.running[j + i] += receded * open;
                        target.holding[j + i] +=
                            receded * (k_at(i, &flown.occupied) - k_at(i + 1, &flown.occupied));
                    }
                    // Still in flight at v: its Cancel was sent at the
                    // change and the lots go on filling until it is
                    // answered.
                    for i in 0..=remaining {
                        let after = k_at(i, &flown.later) - k_at(i + 1, &flown.later);
                        target.terminal[j + i] += receded * after;
                        target.terminal_holding[j + i] +=
                            receded * (k_at(i, &flown.remaining) - k_at(i + 1, &flown.remaining));
                    }
                    for i in 1..=remaining {
                        let gained = flown.later[i] - flown.open[i];
                        target.terminal_profit += receded * gained * edge
                            + money_per_tick
                                * (receded_mark * gained
                                    + receded * (flown.later_mark[i] - flown.open_mark[i]));
                        target.terminal_price_moves += money_per_tick.abs()
                            * (receded_abs * gained
                                + receded * (flown.later_abs[i] - flown.open_abs[i]));
                        target.terminal_capital_seconds +=
                            receded * margins[j + i] * (flown.remaining[0] - flown.remaining[i]);
                    }
                    for i in 1..=remaining {
                        let filled = flown.answered[i] + flown.open[i];
                        let filled_mark = flown.answered_mark[i] + flown.open_mark[i];
                        target.profit += receded * filled * edge
                            + money_per_tick * (receded_mark * filled + receded * filled_mark);
                        target.price_moves += money_per_tick.abs()
                            * (receded_abs * filled
                                + receded * (flown.answered_abs[i] + flown.open_abs[i]));
                        target.capital_seconds +=
                            receded * margins[j + i] * (flown.occupied[0] - flown.occupied[i]);
                    }
                }
            };
            // The cells booked more than θ_s before v: the first ones.
            let together = (1..=g).take_while(|&h| theta(h) > settled_at).count();
            if together > 0 {
                let flown = flight_at(settled_at, work)?;
                for j in 0..count {
                    let (mut masses, mut past) = ([0.0_f64; 4], [0.0_f64; 2]);
                    for h in 1..=together {
                        let cell = step(h, j);
                        for (mass, add) in masses.iter_mut().zip(cell) {
                            *mass += add;
                        }
                        past[0] += cell[0] * (theta(h) - settled_at);
                        past[1] += cell[1] * (theta(h) - settled_at);
                    }
                    let change_seconds = [0, 1].map(|i| (v - settled_at) * masses[i] - past[i]);
                    book(target, j, masses, change_seconds, &flown);
                    // The holding past θ_s, of the changes' first moments.
                    let unfilled_margin: f64 = margins[j + 1..].iter().sum();
                    target.holding[j] += past[0] * slope[0];
                    target.capital_seconds += past[0] * unfilled_margin * slope[0];
                    let remaining = count - j;
                    for i in 0..remaining {
                        target.holding[j + i] += past[1] * (slope[i] - slope[i + 1]);
                    }
                    for i in 1..=remaining {
                        target.capital_seconds += past[1] * margins[j + i] * (slope[0] - slope[i]);
                    }
                }
            }
            for h in together + 1..=g {
                let flown = flight_at(theta(h), work)?;
                for j in 0..count {
                    let cell = step(h, j);
                    let change_time = solved.calendar[if left { h - 1 } else { h }];
                    book(
                        target,
                        j,
                        cell,
                        [cell[0] * change_time, cell[1] * change_time],
                        &flown,
                    );
                }
            }
        }
        cut.filled_lots = cut
            .running
            .iter()
            .chain(&cut.ended)
            .enumerate()
            .map(|(index, mass)| (index % (count + 1)) as f64 * mass)
            .sum();
        cut.terminal_filled_lots = cut
            .terminal
            .iter()
            .enumerate()
            .map(|(k, mass)| k as f64 * mass)
            .sum();
        // The masses telescope to one (and the terminal law to the running
        // mass) exactly; in binary64 each added term, a difference of table
        // reads times a mass (each ≤ 1), carries at most four roundings
        // (`reward::branch_mass_tolerance` per rounding). Terms added at
        // node g: running and ended L + 2 + g·L(L + 5), terminal
        // L + 1 + g·L(L + 3).
        let terms =
            |extra: usize| 4 * (count + 2 + g.saturating_mul(count).saturating_mul(count + extra));
        let terminal: f64 = cut.terminal.iter().sum();
        let running: f64 = cut.running.iter().sum();
        if !((terminal - running).abs()
            <= super::reward::branch_mass_tolerance(terms(3) + terms(5))
            && cut.terminal_profit.is_finite()
            && cut.terminal_capital_seconds.is_finite()
            && cut
                .terminal
                .iter()
                .chain(&cut.terminal_holding)
                .all(|value| value.is_finite()))
        {
            return Err(format!(
                "Unknown: terminal flight of the reference cycle at {v} s is not the running mass"
            ));
        }
        let total: f64 = cut.running.iter().chain(&cut.ended).sum();
        if !(total.is_finite()
            && (total - 1.0).abs() <= super::reward::branch_mass_tolerance(terms(5))
            && cut.profit.is_finite()
            && cut.capital_seconds.is_finite()
            && cut
                .running
                .iter()
                .chain(&cut.ended)
                .chain(&cut.ended_seconds)
                .chain(&cut.holding)
                .all(|value| value.is_finite()))
        {
            return Err(format!(
                "Unknown: truncated reference cycle at {v} s is not one law (mass {total})"
            ));
        }
        let mut error = TruncationError::default();
        // Each term: Σ |error| over the law's entries it moves (`moved`, twice
        // the probability it moves between states) and over the holdings.
        let mut moved = 0.0_f64;
        let mut seconds_sum = Interval::point(0.0);
        let mut add = |mass: f64, seconds: f64| -> Result<()> {
            moved += mass;
            seconds_sum = seconds_sum.add(Interval::point(seconds))?;
            Ok(())
        };
        // (1) The cell booking: the published law against the same law
        // booked at the cells' left ends; masses and seconds are monotone in
        // the booking time.
        let gap = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum::<f64>();
        add(
            gap(&cut.running, &early.running)
                + gap(&cut.ended, &early.ended)
                + gap(&cut.terminal, &early.terminal),
            gap(&cut.holding, &early.holding) + gap(&cut.terminal_holding, &early.terminal_holding),
        )?;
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
        let settled = (1..=g)
            .filter(|&h| v - solved.calendar[h] >= settling)
            .last()
            .unwrap_or(0);
        let cells = |field: fn(&CalendarLot) -> f64| {
            (summed(settled, field)
                + (settled + 1..=g)
                    .map(|h| summed(h, field) + summed(h - 1, field))
                    .sum::<f64>())
                * 2.0
                * live
        };
        let every_cell = |field: fn(&CalendarLot) -> f64| {
            (1..=g)
                .map(|h| summed(h, field) + summed(h - 1, field))
                .sum::<f64>()
                * 2.0
                * live
        };
        let changes = cells(|lot| lot.improve) + cells(|lot| lot.recede);
        let resting_error = summed(g, |lot| lot.fill + lot.improve + lot.recede);
        let last_fill = errors[g].last().map_or(0.0, |lot| lot.fill);
        // The holdings of changed orders differ with the cell (the
        // never-answered share's), so every cell's errors count there.
        let reads_mass = 2.0 * (live * (2.0 * resting_error + last_fill) + changes);
        add(
            reads_mass,
            2.0 * (live * 2.0 * summed(g, |lot| lot.rest_seconds)
                + (every_cell(|lot| lot.improve) + every_cell(|lot| lot.recede)) * v),
        )?;
        let mark_money = 2.0
            * money_per_tick.abs()
            * (live * summed(g, |lot| lot.mark) + cells(|lot| lot.recede_mark));
        // (3) The Cancel flights: each read of the answered share within the
        // law's discretization; the fills an unanswered Cancel would add past
        // the last window, at most its lots; the holding of a never-answered
        // Cancel past its last answer step, at most its whole Keep holding.
        // The discretization covers which masses count as answered by a
        // flight's time (the step law at that time) and the Keep order's
        // terminal flight, read at the law's steps. Each mass is then read
        // at its mean: a receding end with front positions i = 1.. moves
        // at most 2 Σ_i (the fills' error of position i) between its ends,
        // and each end's seconds by the positions' time errors
        // (`FlightMoment`; the improving ends read position 0, exact).
        let receded_total: f64 = (1..=g)
            .map(|h| {
                (0..count)
                    .map(|j| {
                        let (now, before) = (&keep[h], &keep[h - 1]);
                        live * ((now[j + 1].recede - now[j].recede)
                            - (before[j + 1].recede - before[j].recede))
                            .abs()
                    })
                    .sum::<f64>()
            })
            .sum();
        let improved_total: f64 = (1..=g)
            .map(|h| {
                (0..count)
                    .map(|j| {
                        let (now, before) = (&keep[h], &keep[h - 1]);
                        live * ((now[j + 1].improve - now[j].improve)
                            - (before[j + 1].improve - before[j].improve))
                            .abs()
                    })
                    .sum::<f64>()
            })
            .sum();
        let flying = receded_total + improved_total + live * resting(&at[count], count);
        let flight_seconds = knots.last().copied().unwrap_or(0.0);
        let moment_fills: f64 = moment.fills.iter().sum();
        let moment_seconds: f64 = moment
            .seconds
            .iter()
            .zip(&moment.occupied)
            .map(|(seconds, occupied)| seconds + occupied)
            .sum();
        add(
            4.0 * discretization[1] * flying
                + 2.0 * unanswered_at_last * receded_total
                + 4.0 * receded_total * moment_fills,
            2.0 * discretization[1] * flying * flight_seconds
                + 2.0 * never * flying * whole_rest
                + 2.0 * receded_total * (moment_seconds + flight_seconds * moment_fills),
        )?;
        // (4) The terminal flight of a Keep order (above).
        add(2.0 * live * terminal_mass, terminal_seconds.scale(live)?.scale(2.0)?.upper)?;
        // (5) A delayed entrant can differ even without an earlier fill:
        // pre-effect joins survive ahead on the shared marked stream.
        // The terminal cancel flight can
        // reveal displaced queue even when no trade occurred by v.
        let delayed = Interval::point(1.0)
            .sub(Interval::point(clock.immediate_entry_mass(super::model::CommandOperation::Post)))?
            .mul(Interval::point(live))?;
        let touched = Interval::point(post_touch.coupling(g)?)
            .add(Interval::point(discretization[0]))?
            .add(delayed)?
            .upper.min(live);
        add(2.0 * touched, 2.0 * v * touched)?;
        // The published receipts are the rejection share times the clock R
        // (`ConfirmationLatencyLaw::rejected`), so they lie within that
        // share of R's discretization of the full samples' law.
        let receipts_gap = receipts_gap(rejected_discretization, receipts_share);
        add(2.0 * receipts_gap, rejection_last * receipts_gap)?;
        // (8) Acceptance and service are not independent (final design §6):
        // the true law is Σ_r α_r P_r(v) + Rej(v), α_r ∈ [0, π_r] with
        // Σ_r π_r − α_r = ρ in the support, Rej the rejected branch of mass ρ
        // (`ReferenceCycle`). Against the computed (1 − ρ_c) Σ_r π_r P_r(v) +
        // ρ_c R_c(v): |α_r − (1 − ρ_c) π_r| ≤ (π_r − α_r) + ρ_c π_r, so the
        // accepted parts differ by at most ρ + ρ_c in total, the rejected
        // ones by at most ρ + ρ_c: `joint` = ρ̄ + ρ_c, twice, and the time
        // each moved mass may hold to v.
        // At v only what has left the initial entry differs (`joint_moved`).
        let received = if rejection > 0.0 {
            (answered / rejection).min(1.0)
        } else {
            0.0
        };
        let joint = joint_moved(joint, started[g], received);
        add(2.0 * joint, 2.0 * v * joint)?;
        error.seconds = seconds_sum.upper;
        // (6) The law read at v (the ends by v, then the terminal flight's
        // ends) and the computed one both have mass one, so a value V read
        // over them errs by at most (max V − min V) times their total
        // variation, half of Σ |error| over the entries, and that is at most
        // one: `mass`. The states' money spans at most 2 `state_money` (an
        // expected sum of absolute changes from any state), their capital
        // the margin to v, both over that moved probability.
        error.mass = (moved / 2.0).min(1.0);
        // Without the reads a reader prices by entry (`ended_error`): the
        // filled end's and the changes'. The resting law's (how the mass
        // still running lies over the lots filled, which reads A at every
        // lot) has no entry there and stays.
        error.mass_without_reads =
            ((moved - 2.0 * (live * last_fill + changes)) / 2.0).clamp(0.0, 1.0);
        // The same sums of the tables' errors in (2) and (4), with the
        // estimates and with their proved parts.
        let of_reads =
            |nodes: &[Vec<CalendarLot>], reads: &[CalendarLot], limits: &[CalendarLot]| -> f64 {
                let summed = |node: usize, field: fn(&CalendarLot) -> f64| {
                    nodes[node].iter().map(field).sum::<f64>()
                };
                let cells = |field: fn(&CalendarLot) -> f64| {
                    (summed(settled, field)
                        + (settled + 1..=g)
                            .map(|h| summed(h, field) + summed(h - 1, field))
                            .sum::<f64>())
                        * 2.0
                        * live
                };
                let fills = |lots: &[CalendarLot]| lots.iter().map(|lot| lot.fill).sum::<f64>();
                let table_reads = 2.0
                    * (live
                        * (2.0 * summed(g, |lot| lot.fill + lot.improve + lot.recede)
                            + nodes[g].last().map_or(0.0, |lot| lot.fill))
                        + cells(|lot| lot.improve)
                        + cells(|lot| lot.recede));
                let terminal = summed(g, |lot| lot.fill + lot.improve + lot.recede)
                    + answered_steps * summed(g, |lot| lot.fill)
                    + 2.0 * answered_steps * reads[count].recede
                    + past_steps * (summed(months, |lot| lot.fill) + fills(limits))
                    + (answered_steps - past_steps) * fills(reads)
                    + never * (limits[count].recede + summed(g, |lot| lot.fill) + fills(limits));
                table_reads + 2.0 * live * terminal
            };
        error.empirical_mass = ((of_reads(&errors, &read_errors, &whole_errors)
            - of_reads(&proved_nodes, &proved_reads, &proved_whole))
            / 2.0)
            .max(0.0);
        // The resolution's part of (3) and (5): the same terms with the
        // answer laws' resolution in place of their whole discretization
        // (the Post's enters twice: the touch before its answer and the
        // rejections' receipts).
        error.statistical_mass = (4.0 * resolution[1] * flying + 4.0 * resolution[0]) / 2.0;
        error.money = 2.0 * state_money * error.mass + mark_money;
        error.capital_seconds = margin_total * (error.seconds + 2.0 * v * error.mass)
            + margin_total * clock.post_delay(v, live)?.0;
        // (7) And no sum exceeds what the quantities themselves allow: the
        // true holding to v at most v and the terminal flight's at most its
        // seconds (`terminal_order_seconds`); the true money of either part
        // at most `state_money`; the true capital the margin over those
        // seconds.
        let absolute = |entries: &[f64]| entries.iter().map(|entry| entry.abs()).sum::<f64>();
        error.seconds = error
            .seconds
            .min(v + order_seconds + absolute(&cut.holding) + absolute(&cut.terminal_holding));
        error.money = error
            .money
            .min(2.0 * state_money + cut.profit.abs() + cut.terminal_profit.abs());
        error.capital_seconds = error.capital_seconds.min(
            margin_total * (v + order_seconds)
                + cut.capital_seconds.abs()
                + cut.terminal_capital_seconds.abs(),
        );
        // The Post request is certain. This policy sends at most one Cancel,
        // either within the cycle or at authorization end. Bound the joint
        // count error by the farthest vertex of that two-coordinate simplex.
        let request_distance = |total: f64, at_exit: f64| -> Result<f64> {
            let during = Interval::point(cut.requests).sub(Interval::point(total))?;
            let terminal = Interval::point(cut.terminal_requests).sub(Interval::point(at_exit))?;
            let magnitude = |delta: Interval| delta.lower.abs().max(delta.upper.abs());
            Ok(Interval::point(magnitude(during))
                .add(Interval::point(magnitude(terminal)))?
                .upper)
        };
        error.requests = request_distance(1.0, 0.0)?
            .max(request_distance(2.0, 0.0)?)
            .max(request_distance(1.0, 1.0)?);
        cut.error = error;
        if !(cut.error.mass.is_finite()
            && cut.error.seconds.is_finite()
            && cut.error.money.is_finite()
            && cut.error.capital_seconds.is_finite()
            && cut.error.requests.is_finite())
        {
            return Err(format!(
                "Unknown: truncated reference cycle at {v} s has no finite error"
            ));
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
        row: &StepRow,
        origin: i64,
        reference_ticks: Option<f64>,
        variation: super::mark_risk::MarkVariation,
        money_per_lot_tick: f64,
        requests: f64,
        capital_money: f64,
    ) -> Option<Self> {
        let point = row.point;
        let price = point.price?;
        Some(Self {
            origin,
            reference_ticks: reference_ticks?,
            price_change: price.change_ticks,
            variance: variation.point_variance(point.elapsed_seconds)?,
            elapsed: point.elapsed_seconds,
            money_per_lot_tick,
            requests,
            capital_money,
        })
        .filter(|reward| {
            capital_money.is_finite()
                && reward.price_change.is_finite()
                && reward.variance.is_finite()
        })
    }

    /// A waiting row of an inventory-only review: no request, no fees.
    fn of_review(
        review: &InventoryReview,
        row: &StepRow,
        origin: i64,
        capital_money: f64,
    ) -> Option<Self> {
        Self::with(
            row,
            origin,
            review
                .kernel
                .point_prices
                .as_ref()
                .map(|prices| prices.reference_ticks),
            review.mark_variation,
            review.money_per_lot_tick,
            0.0,
            capital_money,
        )
    }

    /// The reward of holding the origin position through the row: its
    /// price change, path risk and margin (`reward::StepReward::hold`).
    fn reward(&self) -> ValueVector {
        let mut step = super::reward::StepReward::at(
            self.origin,
            self.reference_ticks,
            self.money_per_lot_tick,
            self.requests,
        );
        step.hold(
            self.price_change,
            self.variance,
            self.capital_money,
            self.elapsed,
        );
        step.finish()
    }
}

/// The hazards of one market state, with the first-arrival integrals of
/// each time segment memoized across the live order configurations at a cut.
#[derive(Debug, Clone)]
pub(super) struct InventoryReviewKernel {
    channels: usize,
    /// The hazards of the step; None where the evidence leaves a rate
    /// Unknown, and then the review has no rows.
    point: Option<std::sync::Arc<PointHazards>>,
    point_cache: std::sync::Arc<std::sync::Mutex<std::collections::HashMap<(u64, u64), PointIntegrals>>>,
    /// Conditional price response at this cut's memory (K1), and the
    /// identity of the published response it was read from.
    point_prices: Option<std::sync::Arc<PointPrices>>,
    price_response_version_sha256: Option<String>,
}

/// The published response read at one cut: cᵀΦ(L) once, Ψ(L; h_t), and
/// each channel's quantity law weighted by its class mark. No row forms a
/// response of its own.
#[derive(Debug, Clone, PartialEq)]
struct PointPrices {
    /// cᵀΦ(L), by memory coordinate (channel·K + decay).
    response: std::sync::Arc<[f64]>,
    beta: std::sync::Arc<[f64]>,
    /// M̃ at the cut: mid + Ψ(L; h_t), ticks.
    reference_ticks: f64,
    /// Ψ(L; h_t), ticks.
    base_ticks: f64,
    carry_by_decay: Vec<f64>,
    /// Per channel, the law of the service quantity S of one aggregate
    /// trade weighted by d_i(S) + ḡ_i(S)·e_i, from the classes of the
    /// published response (`joint::response::ClassKey`, keyed on the trade's
    /// ordinary quantity with a class of none): the mean price change of a
    /// trade row before it is split by its touch outcome.
    impact: std::sync::Arc<[ServicePmf]>,
    /// The same joint law split by the touch outcome of the trade, at
    /// measure 2·channel + changed: P(touch unchanged / changed | channel),
    /// and the service law and its mark weights conditional on each.
    branch_mass: std::sync::Arc<[f64]>,
    branch_service: std::sync::Arc<[ServicePmf]>,
    branch_impact: std::sync::Arc<[ServicePmf]>,
    /// Conditional Hawkes memory-potential jump E[Ψ(L; G g) | service,
    /// touch branch], excluding the immediate BBO jump.
    branch_memory_kick: std::sync::Arc<[ServicePmf]>,
    /// The same law weighted by the absolute class mark |d_i(S) + ḡ_i(S)·e_i|:
    /// the measure of |price change| per trade (`queue_continuation`'s |C|⁺).
    branch_abs_impact: std::sync::Arc<[ServicePmf]>,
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
        let carry_by_decay: Vec<f64> = (0..beta.len())
            .map(|k| {
                input
                    .memory_h
                    .iter()
                    .enumerate()
                    .map(|(j, channel)| response[j * beta.len() + k] * channel[k])
                    .sum()
            })
            .collect();
        let base_ticks: f64 = carry_by_decay.iter().sum();
        if !input.representative_potential_ticks?.is_finite() {
            return None;
        }
        let mid_ticks = (input.touch.bid_ticks as f64 + input.touch.ask_ticks as f64) / 2.0;
        // The trade rows of every review carry every channel's marks, so a
        // class with mass but no attributed mark or touch outcome leaves the
        // point rows without a price (Unknown). The published response
        // still serves what reads only the event marks (the operator Ψ).
        if source.classes.iter().flatten().any(|class| {
            !class.marked()
                || class.conditional_jump_ticks(false).is_none()
                || class.conditional_jump_ticks(true).is_none()
        }) {
            return None;
        }
        // The class law conditioned on the visible state at the cut.
        let service = input
            .law
            .parameters
            .channels
            .iter()
            .zip(&source.classes)
            .enumerate()
            .map(|(index, (channel, classes))| {
                ServicePmf::joint(
                    &channel.marks,
                    classes,
                    &source.class_probabilities(index, input.features)?,
                )
            })
            .collect::<Option<Vec<_>>>()?;
        let impact = service
            .iter()
            .enumerate()
            .map(|(channel, law)| {
                let excitation = operator.excited(&response, channel, &beta).ok()?;
                // Every class with mass is a class of the response by construction.
                Some(law.weighted(|lots| {
                    source.class_of(channel, lots).map_or(0.0, |class| {
                        class.jump_ticks + class.excitation_strength * excitation
                    })
                }))
            })
            .collect::<Option<Vec<_>>>()?;
        // P(touch changes | class) is a class mark like the price mark.
        let (mut branch_mass, mut branch_service, mut branch_impact, mut branch_memory_kick) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let mut branch_abs_impact = Vec::new();
        for (channel, law) in service.iter().enumerate() {
            let excitation = operator.excited(&response, channel, &beta).ok()?;
            for changed in [false, true] {
                let outcome = |lots: i64| {
                    source
                        .class_of(channel, lots)
                        .and_then(|class| class.touch_change())
                        .map_or(0.0, |change| if changed { change } else { 1.0 - change })
                };
                let conditional = law.weighted(outcome);
                let mass = conditional.tail(0);
                let scale = if mass > 0.0 {
                    let scale = 1.0 / mass;
                    if !scale.is_finite() {
                        return None;
                    }
                    scale
                } else {
                    if law.has_positive_weighted_support(outcome) {
                        return None;
                    }
                    0.0
                };
                branch_mass.push(mass);
                branch_impact.push(law.weighted(|lots| {
                    scale
                        * outcome(lots)
                        * source.class_of(channel, lots).map_or(0.0, |class| {
                            class.conditional_jump_ticks(changed).unwrap_or(0.0)
                                + class.excitation_strength * excitation
                        })
                }));
                branch_memory_kick.push(law.weighted(|lots| {
                    scale
                        * outcome(lots)
                        * source.class_of(channel, lots).map_or(0.0, |class| {
                            class.excitation_strength * excitation
                        })
                }));
                branch_abs_impact.push(law.weighted(|lots| {
                    scale
                        * outcome(lots)
                        * source.class_of(channel, lots).map_or(0.0, |class| {
                            (class.conditional_jump_ticks(changed).unwrap_or(0.0)
                                + class.excitation_strength * excitation).abs()
                        })
                }));
                branch_service.push(conditional.weighted(|_| scale));
            }
        }
        (base_ticks.is_finite()
            && service.len() == input.law.parameters.channels.len())
        .then(|| Self {
            response: response.into(),
            beta: beta.into(),
            reference_ticks: mid_ticks + base_ticks,
            base_ticks,
            carry_by_decay,
            impact: impact.into(),
            branch_mass: branch_mass.into(),
            branch_service: branch_service.into(),
            branch_impact: branch_impact.into(),
            branch_memory_kick: branch_memory_kick.into(),
            branch_abs_impact: branch_abs_impact.into(),
        })
    }

    fn refresh_memory(&mut self, input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<()> {
        let beta_count = self.beta.len();
        if input.law.parameters.beta.as_slice() != self.beta.as_ref()
            || self.response.len() != input.memory_h.len().saturating_mul(beta_count)
            || self.carry_by_decay.len() != beta_count
        {
            return Err("public price basis changed during a memory-only update".into());
        }
        reserve_solver_items::<f64>(work, beta_count)?;
        let carry_by_decay: Vec<f64> = (0..beta_count)
            .map(|k| {
                input
                    .memory_h
                    .iter()
                    .enumerate()
                    .map(|(j, channel)| self.response[j * beta_count + k] * channel[k])
                    .sum()
            })
            .collect();
        let base_ticks: f64 = carry_by_decay.iter().sum();
        if carry_by_decay.iter().any(|value| !value.is_finite()) || !base_ticks.is_finite() {
            return Err("public price memory update is not finite".into());
        }
        self.carry_by_decay = carry_by_decay;
        self.base_ticks = base_ticks;
        self.refresh_reference(&input.touch)
    }

    fn refresh_reference(&mut self, touch: &Touch) -> Result<()> {
        let mid_ticks = (touch.bid_ticks as f64 + touch.ask_ticks as f64) / 2.0;
        let reference_ticks = mid_ticks + self.base_ticks;
        if !reference_ticks.is_finite() {
            return Err("public price reference update is not finite".into());
        }
        self.reference_ticks = reference_ticks;
        Ok(())
    }

    // First-arrival conditioning excludes every earlier jump. The
    // unconditional affine propagator already averages over those jumps.
    fn carried_at(&self, elapsed: f64) -> f64 {
        self.beta
            .iter()
            .zip(&self.carry_by_decay)
            .map(|(&beta, &held)| held * (-beta * elapsed).exp_m1())
            .sum()
    }

    fn memory_offset_at(&self, elapsed: f64) -> f64 {
        self.base_ticks + self.carried_at(elapsed)
    }

    fn carried_interval(&self, elapsed: Interval) -> Result<Interval> {
        let mut carried = Interval::point(0.0);
        for (&beta, &held) in self.beta.iter().zip(&self.carry_by_decay) {
            let exponent = Interval::point(beta).mul(elapsed)?.scale(-1.0)?;
            let moved = exponent.exp()?.sub(Interval::point(1.0))?.scale(held)?;
            carried = carried.add(moved)?;
        }
        Ok(carried)
    }

    fn memory_offset_interval(&self, elapsed: Interval, representative: f64) -> Result<Interval> {
        if !representative.is_finite() {
            return Err("representative market potential is not finite".into());
        }
        Interval::point(self.base_ticks).add(self.carried_interval(elapsed)?)?
            .sub(Interval::point(representative))
    }

    fn price(&self, touch: &Touch, row: &StepRow, carried: f64) -> Result<PointPrice> {
        let (carried_ticks, change_ticks) = match (row.event, row.aggregate_channel) {
            (EventTag::AggregateTrade { .. }, Some(channel)) => {
                let impact = match row.measure {
                    Some(measure) => self.branch_impact.get(measure),
                    None => self.impact.get(channel),
                }
                .ok_or("price response lacks the row's channel")?;
                // The mean over the whole joint law, the class of no
                // ordinary quantity included.
                (carried, impact.tail(0) + carried)
            }
            (EventTag::AggregateTrade { .. }, None) => {
                return Err("aggregate trade row lacks its channel".into());
            }
            (EventTag::TouchShift { .. }, _) => {
                let shift = ((row.bid_after_ticks + row.ask_after_ticks)
                    - (touch.bid_ticks + touch.ask_ticks)) as f64
                    / 2.0;
                (shift + carried, shift + carried)
            }
            (EventTag::Horizon, _) => (carried, carried),
        };
        if !(change_ticks.is_finite() && carried_ticks.is_finite()) {
            return Err("conditional price response overflow".into());
        }
        Ok(PointPrice {
            change_ticks,
            carried_ticks,
        })
    }
}

impl InventoryReviewKernel {
    fn new(input: &KernelInput<'_>, work: &mut dyn SolverWork) -> Result<(Self, std::sync::Arc<[StepRow]>)> {
        input.validate()?;
        let p = &input.law.parameters;
        let n = p.channels.len();
        let beta_count = p.beta.len();
        let coefficient_count = n.saturating_mul(beta_count);
        let excitation_values = p
            .excitation
            .iter()
            .flat_map(|channel| channel.iter())
            .map(|row| row.len())
            .sum::<usize>();
        let mark_bins = p
            .channels
            .iter()
            .map(|channel| channel.marks.bins.len())
            .sum::<usize>();
        let work_units = n
            .saturating_mul(input.features.len())
            .saturating_add(excitation_values)
            .saturating_add(mark_bins);
        work.charge(work_units)?;
        reserve_solver_buffers(
            work,
            &[
                (coefficient_count, std::mem::size_of::<f64>()),
                (beta_count, std::mem::size_of::<f64>()),
                (
                    mark_bins,
                    std::mem::size_of::<crate::joint::hawkes::MarkBin>(),
                ),
            ],
        )?;
        // The baseline of each channel: its logistic at the cut's covariates.
        let baseline_points = PointHazards::baseline_rates(input);
        let coefficient_points = PointHazards::excitation_rates(input);
        for channel in &p.channels {
            validate_aggregate_quantity(&channel.marks)?;
        }
        let mut kernel = Self {
            channels: n,
            point_prices: PointPrices::new(input).map(std::sync::Arc::new),
            price_response_version_sha256: input.price_response_version_sha256.map(str::to_owned),
            point: PointHazards::shift_law(input.execution).and_then(|shifts| {
                PointHazards::new(baseline_points, coefficient_points, p.beta.clone(), shifts)
            }).map(std::sync::Arc::new),
            point_cache: Default::default(),
        };
        let rows = kernel.review_rows(input, None, work)?;
        Ok((kernel, rows))
    }

    /// First-arrival integrals of one segment, memoized across the rows and
    /// command nodes of the cut; None when the evidence leaves the hazards
    /// Unknown.
    fn point_integrals(
        &mut self,
        a: f64,
        b: f64,
        work: &mut dyn SolverWork,
    ) -> Result<Option<PointIntegrals>> {
        let Some(point) = &self.point else {
            return Ok(None);
        };
        let key = (a.to_bits(), b.to_bits());
        if let Ok(cache) = self.point_cache.try_lock()
            && let Some(integrals) = cache.get(&key)
        {
            return Ok(Some(integrals.clone()));
        }
        reserve_solver_items::<((u64, u64), PointIntegrals)>(work, 1)?;
        reserve_solver_items::<(f64, f64, f64)>(work, self.channels.saturating_add(2))?;
        let carry = self.point_prices.as_ref().map(|prices| prices.carry_by_decay.as_slice());
        let integrals = point.integrals(a, b, carry, work)?;
        const RETAINED_BYTES: usize = 512 * 1024;
        let entry_bytes = std::mem::size_of::<((u64, u64), PointIntegrals)>()
            .saturating_add(self.channels.saturating_mul(std::mem::size_of::<(f64, f64, f64)>()))
            .saturating_mul(2);
        if let Ok(mut cache) = self.point_cache.try_lock()
            && cache.len() < RETAINED_BYTES / entry_bytes
        {
            cache.insert(key, integrals.clone());
        }
        Ok(Some(integrals))
    }

    /// The rows of one step from the cut: per time bucket (the shared
    /// arrival strata below the horizon) one row per aggregate channel and
    /// per touch shift with positive mass, and the row on which nothing
    /// happens by the horizon. Unknown without the cut's hazards.
    fn review_rows(
        &mut self,
        input: &KernelInput<'_>,
        previous: Option<(f64, &[StepRow])>,
        work: &mut dyn SolverWork,
    ) -> Result<std::sync::Arc<[StepRow]>> {
        // Both construction and refresh provide validated inputs.
        let horizon = input.horizon_seconds;
        work.charge(ARRIVAL_BOUNDARIES_NS.len().saturating_add(2))?;
        reserve_solver_items::<f64>(work, ARRIVAL_BOUNDARIES_NS.len().saturating_add(2))?;
        let breaks: Vec<f64> = std::iter::once(0.0)
            .chain(
                ARRIVAL_BOUNDARIES_NS
                    .into_iter()
                    .map(|ns| ns as f64 / 1e9)
                    .filter(|&seconds| seconds < horizon),
            )
            .chain(std::iter::once(horizon))
            .collect();
        let unknown = || -> String {
            "Unknown: the cut has no point hazards (no covered touch exposure, or a rate that is not finite)".into()
        };
        // Completed standard segments strictly before the old horizon
        // have the same geometry and conditional moments at either cut.
        // A partial terminal segment can differ even when its left edge matches.
        let (reused, first_segment) = previous.map_or((&[][..], 0), |(old_horizon, rows)| {
            let first_segment = breaks[1..].partition_point(|end| {
                *end < old_horizon && *end < horizon
            });
            let through = breaks[first_segment];
            let retained = rows.partition_point(|row| {
                row.event != EventTag::Horizon && row.time_support_seconds.upper <= through
            });
            (&rows[..retained], first_segment)
        });
        let point_hazards = self.point.as_ref().ok_or_else(unknown)?;
        let (up_fraction, survival) = (point_hazards.up_fraction, point_hazards.survival(horizon));
        let survival_bounds = point_hazards.survival_enclosure(horizon, work)?
            .hull(Interval::point(survival)).probability()?;
        let spread = input.touch.spread_ticks();
        let rows_per_segment = self.channels.saturating_add(4);
        let capacity = (breaks.len() - 1 - first_segment)
            .saturating_mul(rows_per_segment)
            .saturating_add(1);
        reserve_solver_items::<StepRow>(work, capacity)?;
        let mut rows = Vec::with_capacity(capacity);
        for segment in breaks[first_segment..].windows(2) {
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
                let point = integrals.row(&integrals.channels[channel], a, b)?;
                if point.probability > 0.0 || point.probability_bounds.upper > 0.0 {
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
                let whole = integrals.row(&integrals.shifts[side_index], a, b)?;
                let up_share = if spread <= 1 {
                    0.0
                } else {
                    up_fraction[side_index]
                };
                for up in [true, false] {
                    let point = whole.with_share(if up { up_share } else { 1.0 - up_share })?;
                    let probability = point.probability;
                    if !(probability > 0.0 || point.probability_bounds.upper > 0.0) {
                        continue;
                    }
                    let delta = if up {
                        1
                    } else {
                        -input.touch.next_gap_ticks[side_index]
                    };
                    let (mut bid, mut ask) = (input.touch.bid_ticks, input.touch.ask_ticks);
                    if side > 0 {
                        bid += delta
                    } else {
                        ask -= delta
                    }
                    rows.push(StepRow {
                        event: EventTag::TouchShift { side, up },
                        time_support_seconds: support,
                        aggregate_channel: None,
                        bid_after_ticks: bid,
                        ask_after_ticks: ask,
                        measure: None,
                        touch_changed: false,
                        point,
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
            point: PointRow {
                probability: survival,
                probability_bounds: survival_bounds,
                elapsed_seconds: horizon,
                elapsed_seconds_bounds: Interval::point(horizon),
                time_moment_bounds: survival_bounds.scale(horizon)?
                    .hull(Interval::point(survival * horizon)),
                carried_ticks_bounds: Interval::point(0.0),
                price: None,
            },
        });
        // The conditional price of every row at this cut's memory.
        if let Some(prices) = &self.point_prices {
            work.charge(rows.len().saturating_mul(prices.response.len()))?;
            for row in rows.iter_mut() {
                let carried = if row.event == EventTag::Horizon {
                    prices.carried_at(horizon)
                } else {
                    row.point.price.map_or(0.0, |price| price.carried_ticks)
                };
                row.point.price = Some(prices.price(&input.touch, row, carried)?);
                if row.event == EventTag::Horizon {
                    row.point.carried_ticks_bounds = prices.carried_interval(
                        Interval::point(horizon),
                    )?.hull(Interval::point(carried));
                }
            }
            // A trade row is two event nodes (final design §5): the touch
            // unchanged after the trade, or changed with it, each with its
            // own service quantity law and price change, split here once for
            // every consumer.
            work.charge(rows.len().saturating_mul(2))?;
            let capacity = reused.len().saturating_add(rows.len().saturating_mul(2));
            work.charge(reused.len())?;
            reserve_solver_items::<StepRow>(work, capacity)?;
            let mut split = Vec::with_capacity(capacity);
            split.extend_from_slice(reused);
            for row in rows {
                let (EventTag::AggregateTrade { .. }, Some(channel)) =
                    (row.event, row.aggregate_channel)
                else {
                    split.push(row);
                    continue;
                };
                for changed in [false, true] {
                    let measure = 2 * channel + usize::from(changed);
                    let mass = *prices
                        .branch_mass
                        .get(measure)
                        .ok_or("price response lacks the row's channel")?;
                    if mass <= 0.0 {
                        continue;
                    }
                    let mut branch = row.clone();
                    branch.measure = Some(measure);
                    branch.touch_changed = changed;
                    branch.point = branch.point.with_share(mass)?;
                    if let Some(price) = branch.point.price.as_mut() {
                        price.change_ticks =
                            prices.branch_impact[measure].tail(0) + price.carried_ticks;
                    }
                    split.push(branch);
                }
            }
            rows = split;
        } else if rows
            .iter()
            .any(|row| matches!(row.event, EventTag::AggregateTrade { .. }))
        {
            // Without the published joint law a trade row cannot be split by
            // its touch outcome, and the touch shifts leave out the changes
            // of trade milliseconds (they belong to the trade's node): an
            // unsplit row would keep every order past a change the law
            // counts nowhere. No path values such a review.
            return Err("Unknown: no published joint law splits the review's trade rows by their touch outcome".into());
        } else if !reused.is_empty() {
            let capacity = reused.len().saturating_add(rows.len());
            work.charge(reused.len())?;
            reserve_solver_items::<StepRow>(work, capacity)?;
            let mut combined = Vec::with_capacity(capacity);
            combined.extend_from_slice(reused);
            combined.extend(rows);
            rows = combined;
        }
        // The shared slice is allocated while the temporary vector is live.
        reserve_solver_items::<StepRow>(work, rows.len())?;
        reserve_solver_items::<usize>(work, 2)?;
        Ok(rows.into())
    }

    fn with_condition(
        &self,
        input: &KernelInput<'_>,
        memory_changed: bool,
        shifts: ([f64; 2], [f64; 2]),
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let previous = self
            .point
            .as_ref()
            .ok_or("public condition kernel has no reusable Hawkes basis")?;
        let parameters = &input.law.parameters;
        let channels = parameters.channels.len();
        let beta_count = parameters.beta.len();
        let coefficient_count = channels.saturating_mul(beta_count);
        let excitation_values = if memory_changed {
            parameters.excitation.iter().flatten().map(Vec::len).sum::<usize>()
        } else {
            0
        };
        work.charge(excitation_values
            .saturating_add(coefficient_count)
            .saturating_add(channels))?;
        reserve_solver_buffers(
            work,
            &[
                (
                    channels,
                    std::mem::size_of::<f64>() + std::mem::size_of::<Vec<f64>>(),
                ),
                (coefficient_count, std::mem::size_of::<f64>()),
                (beta_count, 2 * std::mem::size_of::<f64>()),
                (std::mem::size_of::<PointHazards>() + 2 * std::mem::size_of::<usize>(), 1),
                (self.price_response_version_sha256.as_ref().map_or(0, String::capacity), 1),
            ],
        )?;

        // The structural key already matched covariates and the mark response.
        let coefficients = if memory_changed {
            PointHazards::excitation_rates(input)
        } else {
            previous.coefficients.clone()
        };
        let mut kernel = self.clone();
        let densities_changed = previous.coefficients != coefficients || previous.shift != shifts.0;
        if densities_changed || previous.up_fraction != shifts.1 {
            let point = PointHazards::new(
                previous.baseline.clone(), coefficients, previous.beta.clone(), shifts,
            ).ok_or("Unknown: refreshed Hawkes point hazards are unavailable")?;
            kernel.point = Some(std::sync::Arc::new(point));
        }

        let mut carry_changed = false;
        if memory_changed
            && let Some(prices) = self.point_prices.as_deref()
            && let Some(updated) = kernel.point_prices.as_mut()
        {
            reserve_solver_items::<PointPrices>(work, 1)?;
            reserve_solver_items::<f64>(work, prices.carry_by_decay.len())?;
            let updated = std::sync::Arc::make_mut(updated);
            updated.refresh_memory(input, work)?;
            carry_changed = updated.carry_by_decay.iter().zip(&prices.carry_by_decay)
                .any(|(new, old)| new.to_bits() != old.to_bits());
        }
        // The direction split is applied while building the rows. A change
        // in the split alone leaves all segment moments valid.
        if densities_changed || carry_changed {
            work.reserve(std::mem::size_of_val(self.point_cache.as_ref())
                + 2 * std::mem::size_of::<usize>())?;
            kernel.point_cache = Default::default();
        }
        Ok(kernel)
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
            || self
                .representative_potential_ticks
                .is_some_and(|potential| !potential.is_finite())
            || self.price_response.is_some() != self.price_response_version_sha256.is_some()
            || self.price_response_version_sha256
                .is_some_and(|version| !super::model::is_sha256(version))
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
#[derive(Debug, Clone, PartialEq)]
struct PointHazards {
    baseline: Vec<f64>,
    coefficients: Vec<Vec<f64>>,
    beta: Vec<f64>,
    total_baseline: f64,
    total_coefficients: Vec<f64>,
    shift: [f64; 2],
    up_fraction: [f64; 2],
}

/// An unmarked cell of a frozen public first-arrival measure. Its raw
/// moment is in seconds from the conditioning state.
#[derive(Clone, Copy)]
pub(super) struct PublicArrivalCell {
    pub source: RowSource,
    pub time_support_ns: [u64; 2],
    pub mass: Interval,
    pub first_moment: Interval,
}

/// A cell of the public marginal. Its time and mark may remain latent at
/// the actual review if a private event or Funding stops the action first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PublicSuccessorSupport {
    pub source: RowSource,
    pub trade: Option<PublicTradeSupport>,
    /// The latest retained L2 delta ends at the actual committed Core book.
    /// False when no aligned terminal depth observation is available.
    pub depth_history_matches_cut: bool,
    /// The latest retained Official Mark receipt pair ends at the actual
    /// committed Mark. This is alignment evidence, not a future point law.
    pub mark_history_matches_cut: bool,
    /// Latest receipt time of a rejection or terminating Amend. The
    /// replacement never rested, and its capital lease can run until this
    /// clock.
    pub replacement_receipt_by_ns: [Option<u64>; 2],
    pub rejected_predecessors: [Option<u64>; 2],
    /// The full successor marginal could not be materialized within the
    /// publication resources. The single unread cell retains unit mass.
    pub resource_limited: bool,
}

#[derive(Clone, Copy)]
enum OpeningQueueCoverage {
    Expanded,
    Unobserved,
    Budget,
}

#[derive(Clone, Copy)]
struct ReplacementReceiptSupport {
    early: (u64, Interval),
    late: (u64, Interval),
    rejected_predecessor: Option<u64>,
}

impl ReplacementReceiptSupport {
    fn from_clock(
        state: &joint_fill::State,
        command: joint_fill::PendingCommand,
        in_flight: bool,
        latency: &super::model::ConfirmationLatencyLaw,
        decision_ns: u64,
        checkpoint: u64,
        end: u64,
    ) -> Result<Option<Self>> {
        use super::model::CommandOperation;
        let has_dependents = state.deferred.iter().flatten()
            .any(|waiting| waiting.after_ack.contains(&command.id));
        let (operation, law) = match command.kind {
            joint_fill::CommandKind::Post => (CommandOperation::Post, 0),
            joint_fill::CommandKind::Cancel if has_dependents => (CommandOperation::Cancel, 1),
            joint_fill::CommandKind::Cancel => return Ok(None),
            joint_fill::CommandKind::Amend { .. } => (CommandOperation::Amend, 2),
        };
        if decision_ns > state.time {
            return Err("joint command decision follows the conditioning cut".into());
        }
        let one = Interval::point(1.0);
        let zero = Interval::point(0.0);
        let unknown = Interval::new(0.0, 1.0)?;
        let error = latency.discretization();
        let incidence = |read: &dyn Fn(f64) -> Option<f64>, law: usize, at: u64| -> Result<Option<Interval>> {
            let elapsed = public_elapsed_ns([decision_ns; 2], [at; 2])?;
            let (Some(lower), Some(upper)) = (read(elapsed.lower), read(elapsed.upper)) else {
                return Ok(None);
            };
            Ok(Some(Interval::new(lower, upper)?
                .add(Interval::new(-error[law], error[law])?)?.probability()?))
        };
        let outcome = |at| -> Result<Option<Interval>> {
            let rejected = incidence(&|seconds| latency.rejected_point(operation, seconds), law, at)?;
            if operation != CommandOperation::Amend || has_dependents {
                return Ok(rejected);
            }
            let terminated = incidence(&|seconds| latency.terminated_point(seconds), 3, at)?;
            if rejected.is_none() && terminated.is_none() {
                return Ok(None);
            }
            Ok(Some(rejected.unwrap_or(unknown).add(terminated.unwrap_or(unknown))?.probability()?))
        };
        let (past_outcome, survival) = if in_flight {
            let Some(answered) = incidence(&|seconds| latency.answered_point(operation, seconds), law, state.time)? else {
                return Ok(None);
            };
            let survival = one.sub(answered)?.probability()?;
            if survival.lower == 0.0 {
                return Ok(None);
            }
            (outcome(state.time)?.unwrap_or(unknown), survival)
        } else {
            (zero, one)
        };
        let by = |at| -> Result<Option<Interval>> {
            if at <= state.time {
                return Ok(Some(zero));
            }
            let Some(cumulative) = outcome(at)? else {
                return Ok(None);
            };
            let increment = cumulative.sub(past_outcome)?.probability()?;
            Ok(Some(Self::probability_ratio(increment, survival)?))
        };
        let Some(late) = by(end)?.filter(|mass| mass.lower > 0.0) else {
            return Ok(None);
        };
        let early = by(checkpoint)?.unwrap_or(Interval::new(0.0, late.upper)?);
        Ok(Some(Self {
            early: (checkpoint, early),
            late: (end, late),
            rejected_predecessor: has_dependents.then_some(command.id),
        }))
    }

    fn on_opening_atom(self, mass_lower: f64) -> Result<Option<Self>> {
        let one = Interval::point(1.0);
        let condition = |(at, mass): (u64, Interval)| -> Result<_> {
            // The unselected opening atoms can carry up to 1 - P(atom) of
            // either outcome. Divide through by P(atom) using its lower bound.
            let conditioned = if mass_lower == 0.0 {
                if mass.lower == 1.0 || mass.upper == 0.0 { mass } else { Interval::new(0.0, 1.0)? }
            } else {
                let selected = Interval::point(mass_lower);
                let complement = one.sub(mass)?.probability()?;
                let lower = one.sub(Self::probability_ratio(complement, selected)?)?.lower.max(0.0);
                let upper = Self::probability_ratio(mass, selected)?.upper;
                Interval::new(lower, upper)?
            };
            Ok((at, conditioned))
        };
        let early = condition(self.early)?;
        let late = condition(self.late)?;
        Ok((late.1.lower > 0.0).then_some(Self { early, late, ..self }))
    }

    fn probability_ratio(numerator: Interval, denominator: Interval) -> Result<Interval> {
        if denominator.lower <= 0.0 {
            return Err("joint receipt conditioning has no positive mass".into());
        }
        let divide = |n: f64, d: f64| {
            Interval::point(n.min(d)).div_positive(Interval::point(d))
        };
        Interval::new(
            divide(numerator.lower, denominator.upper)?.lower.max(0.0),
            divide(numerator.upper, denominator.lower)?.upper.min(1.0),
        )
    }

    fn branches(self) -> Result<[(Option<u64>, Interval); 3]> {
        let (early_ns, early) = self.early;
        let (late_ns, late) = self.late;
        Ok([
            (Some(early_ns), early),
            (Some(late_ns), late.sub(early)?.probability()?),
            (None, Interval::point(1.0).sub(late)?.probability()?),
        ])
    }
}

/// Safe duration support by subtraction of two absolute time cells.
fn public_elapsed_ns([before_first, before_last]: [u64; 2], [after_first, after_last]: [u64; 2]) -> Result<Interval> {
    let least = Interval::from_integer(i128::from(after_first.saturating_sub(before_last)));
    let most = Interval::from_integer(i128::from(after_last.saturating_sub(before_first)));
    least.hull(most).div_positive(Interval::point(1e9))
        .map(|span| span.max(Interval::point(0.0)))
}

type EconomicPublicPartitionKey = (usize, [u64; 2], u64, bool);

#[derive(Clone, Copy)]
struct EconomicPublicCell {
    arrival: PublicArrivalCell,
    trade: Option<PublicTradeSupport>,
    successor_market: Option<usize>,
}

struct EconomicMarketNode {
    memory: Vec<Interval>,
    features: Vec<Interval>,
    bbo: Option<[i64; 2]>,
    touch_atoms: Option<[i64; 2]>,
    time_support_ns: [u64; 2],
}

/// Shared only inside one frozen Core cut. The partition key includes the
/// entire public node identity and the time support. Distinct projected
/// trade nodes receive distinct identities even when their BBOs coincide.
#[derive(Default)]
pub(super) struct EconomicPublicPartitions {
    cells: std::collections::BTreeMap<EconomicPublicPartitionKey, Vec<EconomicPublicCell>>,
    markets: Vec<EconomicMarketNode>,
}

impl EconomicPublicPartitions {
    fn push_market_node(
        &mut self,
        input: &KernelInput<'_>,
        next: &PublicHawkesState<'_>,
        time_support_ns: [u64; 2],
        mark: Option<PublicTradeEvidence>,
        work: &mut dyn SolverWork,
    ) -> Result<usize> {
        use super::model::MarketFeature;
        if self.markets.len() == self.markets.capacity() {
            let additional = self.markets.capacity().max(1);
            reserve_solver_items::<EconomicMarketNode>(work, additional)?;
            self.markets.try_reserve_exact(additional)
                .map_err(|_| "joint public market allocation failed")?;
        }
        let width = next.memory.len().saturating_add(input.law.features.len());
        work.charge(width)?;
        reserve_solver_items::<Interval>(work, width)?;
        let touch_atoms = mark.and_then(|mark| mark.touch_quantities)
            .map(|quantities| quantities.after);
        let imbalance = touch_atoms.and_then(|after| {
            let [bid, ask] = after.map(i128::from);
            (bid >= 0 && ask >= 0 && bid + ask > 0).then_some((bid, ask))
        }).map(|(bid, ask)| {
            Interval::from_integer(bid - ask).div_positive(Interval::from_integer(bid + ask))
        }).transpose()?;
        let unknown = Interval::new(-1.0, 1.0)?;
        let features = input.law.features.iter().map(|coordinate| match coordinate {
            MarketFeature::Intercept => Interval::point(1.0),
            MarketFeature::DisabledReference => Interval::point(0.0),
            MarketFeature::DepthImbalance { levels: 1 } => imbalance.unwrap_or(unknown),
            MarketFeature::DepthImbalance { .. } | MarketFeature::ReferenceImbalance => unknown,
        }).collect();
        self.markets.push(EconomicMarketNode {
            memory: next.memory.clone(),
            features,
            bbo: mark.map(|mark| mark.bbo_ticks),
            touch_atoms,
            time_support_ns,
        });
        Ok(self.markets.len())
    }
}

impl PublicArrivalCell {
    /// Visit a complete partition of the public trade cell. The installed
    /// quantity bins and geometric tail supply the mass. Split out exact
    /// sizes with same-event BBO observations and keep every intervening
    /// range and the open tail on the same Hawkes basis.
    pub(super) fn trade_successors<'a>(
        &self,
        hawkes: &PublicHawkesState<'a>,
        incoming_ns: [u64; 2],
        bbo_ticks: Option<[i64; 2]>,
        touch_atoms: Option<[i64; 2]>,
        response: Option<&crate::joint::response::PriceResponse>,
        work: &mut dyn SolverWork,
        mut visit: impl FnMut(&PublicHawkesState<'a>, Self, PublicTradeSupport, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        let RowSource::Channel(channel) = self.source else {
            return Err("total-quantity cell requires an aggregate trade channel".into());
        };
        let channel_law = hawkes.law.parameters.channels.get(channel)
            .ok_or("unknown public quantity channel")?;
        let resting_side = match channel_law.kind {
            crate::joint::hawkes::EventKind::ConsumeBid => 0,
            crate::joint::hawkes::EventKind::ConsumeAsk => 1,
            _ => return Err("aggregate trade source has no resting side".into()),
        };
        let response = response.filter(|response| {
            bbo_ticks.is_some() && response.market_parameters_sha256 == hawkes.law.parameters_sha256
        });
        let classes = response.and_then(|model| model.joint_classes.get(channel));
        let mark_count = classes.into_iter().flatten()
            .map(|class| class.aligned_marks.len()).fold(0usize, usize::saturating_add);
        work.charge(mark_count.saturating_mul(mark_count.max(1).ilog2() as usize + 1))?;
        reserve_solver_items::<i64>(work, mark_count)?;
        let mut exact: Vec<i64> = classes.into_iter().flatten()
            .flat_map(|class| &class.aligned_marks)
            .filter(|(mark, _)| mark.event_offset_ms == Some(0))
            .map(|(mark, _)| mark.total_lots)
            .collect();
        exact.sort_unstable();
        exact.dedup();
        let marks = &channel_law.marks;
        work.charge(marks.bins.len().saturating_add(1))?;
        let normalizer = Interval::sum(marks.bins.iter().map(|bin| Interval::point(bin.probability))
            .chain(std::iter::once(Interval::point(marks.tail_probability))))?;
        let elapsed = public_elapsed_ns(incoming_ns, self.time_support_ns)?;
        let mut total = Interval::point(0.0);
        let mut split = |initial: i64, ceiling: Option<i64>, weight: f64, work: &mut dyn SolverWork| -> Result<()> {
            if weight == 0.0 {
                return Ok(());
            }
            let weight = Interval::point(weight).div_positive(normalizer)?.probability()?;
            let start = exact.partition_point(|&size| size < initial);
            let mut lower = Some(initial);
            let mut emit = |lower: i64, upper: Option<i64>, work: &mut dyn SolverWork| -> Result<()> {
                work.charge(1)?;
                let fraction = match ceiling {
                    Some(ceiling) => {
                        let upper = upper.ok_or("finite Hawkes quantity bin has an open split")?;
                        let count = |lo, hi| Interval::from_integer(i128::from(hi) - i128::from(lo) + 1);
                        count(lower, upper).div_positive(count(initial, ceiling))?.probability()?
                    }
                    None => PublicHawkesState::geometric_quantity_fraction(
                        marks.tail_success, lower - initial, upper.map(|hi| hi - lower + 1), work,
                    )?,
                };
                let share = weight.mul(fraction)?.probability()?;
                total = total.add(share)?;
                self.trade_quantity_successors(
                    hawkes, elapsed, resting_side, (lower, upper), channel, share, bbo_ticks, touch_atoms, response, work, &mut visit,
                )
            };
            for &size in exact[start..].iter().take_while(|&&size| ceiling.is_none_or(|hi| size <= hi)) {
                let from = lower.ok_or("Hawkes quantity split follows the integer limit")?;
                if from < size {
                    emit(from, Some(size - 1), work)?;
                }
                // The open geometric suffix must also cover values above
                // the integer-representable retained marks.
                if size == i64::MAX && ceiling.is_none() {
                    lower = Some(size);
                    break;
                }
                emit(size, Some(size), work)?;
                lower = size.checked_add(1);
            }
            if let Some(lower) = lower.filter(|&lo| ceiling.is_none_or(|hi| lo <= hi)) {
                emit(lower, ceiling, work)?;
            }
            Ok(())
        };
        for bin in &marks.bins {
            split(bin.lower, Some(bin.upper), bin.probability, work)?;
        }
        split(marks.tail_start, None, marks.tail_probability, work)?;
        if !total.contains(1.0) {
            return Err("Hawkes quantity successors do not enclose unit conditional mass".into());
        }
        Ok(())
    }

    /// Interpret one part of the quantity partition. Aligned public
    /// observations identify neither own fills nor Official Mark changes.
    #[allow(clippy::too_many_arguments)]
    fn trade_quantity_successors<'a>(
        &self,
        hawkes: &PublicHawkesState<'a>,
        elapsed: Interval,
        resting_side: usize,
        quantity: (i64, Option<i64>),
        channel: usize,
        share: Interval,
        bbo_ticks: Option<[i64; 2]>,
        touch_atoms: Option<[i64; 2]>,
        response: Option<&crate::joint::response::PriceResponse>,
        work: &mut dyn SolverWork,
        visit: &mut impl FnMut(&PublicHawkesState<'a>, Self, PublicTradeSupport, &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        let (lower, upper) = quantity;
        let mass = self.mass.mul(share)?.probability()?;
        if mass.upper == 0.0 {
            return Ok(());
        }
        let next = hawkes.after_event(elapsed, Some((channel, lower, upper)), work)?;
        let moment = self.first_moment.mul(share)?.max(Interval::point(0.0));
        let mut partition = Interval::point(0.0);
        let mut emit = |
            empirical_share: Interval,
            certified_share: Interval,
            evidence,
            work: &mut dyn SolverWork,
        | -> Result<()> {
            partition = partition.add(empirical_share)?;
            let part = mass.mul(certified_share)?.probability()?;
            if part.upper == 0.0 {
                return Ok(());
            }
            // The aligned fraction does not identify which times within
            // the cell carry the mark. Intersect its direct support with
            // the parent's moment minus the complement's moment support.
            let remaining = mass.sub(part)?.probability()?;
            let by_support = part.mul(elapsed)?.max(Interval::point(0.0));
            let from_parent = moment.sub(remaining.mul(elapsed)?)?;
            let first_moment = by_support.clamp(from_parent.lower, from_parent.upper)?;
            visit(&next, Self {
                source: self.source,
                time_support_ns: self.time_support_ns,
                mass: part,
                first_moment,
            }, PublicTradeSupport { resting_side, quantity, aligned: evidence }, work)
        };
        let one = Interval::point(1.0);
        let (Some(response), Some(bbo_ticks)) = (response.filter(|_| upper == Some(lower)), bbo_ticks) else {
            return emit(one, one, None, work);
        };

        let project = |mark: crate::joint::response::AlignedTradeMark| {
            if let (Some(touch), Some(quantities)) = (touch_atoms, mark.touch_quantities)
                && quantities.before != touch
            {
                return None;
            }
            PublicTradeEvidence::project(mark, bbo_ticks, resting_side)
        };
        let mut aligned = response.aligned_trade_shares(
            channel, lower, |mark| project(*mark).is_some(), work,
        )?;
        if aligned.marks.is_empty() {
            return emit(one, one, None, work);
        }
        // The aligned shares measure the retained observations. Their
        // rounding bounds give no out-of-sample coverage of a depth mark.
        // Use the empirical shares to order candidate successors and keep
        // the entire feasible unobserved support at this quantity.
        let count = aligned.marks.len();
        work.charge(count.saturating_mul(count.ilog2() as usize + 1))?;
        aligned.marks.sort_unstable_by(|(_, left), (_, right)| right.upper.total_cmp(&left.upper));
        let unknown = Interval::new(0.0, 1.0)?;
        emit(aligned.unresolved, unknown, None, work)?;
        for (mark, fraction) in aligned.marks {
            let evidence = project(mark).ok_or("invalid projected public mark")?;
            emit(fraction, unknown, Some(evidence), work)?;
        }
        if !partition.contains(1.0) {
            return Err("aligned trade marks do not enclose unit conditional mass".into());
        }
        Ok(())
    }
}

/// One public print cell shared by both FIFO states. An open upper
/// endpoint keeps the Hawkes tail even when a working order's service
/// has already saturated. The rest of the placement law must condition
/// on this same cell, including when there is no aligned quote.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PublicTradeSupport {
    pub resting_side: usize,
    pub quantity: (i64, Option<i64>),
    pub aligned: Option<PublicTradeEvidence>,
}

impl PublicTradeSupport {
    /// Bound the lots the print can serve at one observed working order.
    /// The print is at one price and consumes one passive side. It cannot
    /// serve both FIFO states or identify removals from other causes.
    pub(super) fn service_upper_lots(&self, side: usize, order: joint_fill::Order) -> u64 {
        if side != self.resting_side
            || self.aligned.as_ref().is_some_and(|mark| mark.print_ticks != order.price_ticks)
        {
            return 0;
        }
        let cap = order.ahead.saturating_add(order.remaining);
        let total = self.quantity.1.map_or(cap, |lots| u64::try_from(lots).unwrap_or(cap));
        self.aligned.as_ref().map_or(cap, |mark| mark.same_price_service_upper_lots)
            .min(total).min(cap)
    }
}

/// Retained public trade/BBO observation at this cut, in venue units.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PublicTradeEvidence {
    pub print_ticks: i64,
    pub bbo_ticks: [i64; 2],
    pub touch_quantities: Option<crate::joint::response::TouchQuantities>,
    /// Exact ordinary print quantity from the aligned trade record.
    pub ordinary_service_lots: Option<u64>,
    /// Same-price ordinary service has this upper bound, including when
    /// ordinary quantity is unclassified. It may be zero at any own order.
    pub same_price_service_upper_lots: u64,
}

impl PublicTradeEvidence {
    fn project(
        mark: crate::joint::response::AlignedTradeMark,
        [bid, ask]: [i64; 2],
        resting_side: usize,
    ) -> Option<Self> {
        let bid_after = bid.checked_add(mark.bid_change_ticks)?;
        let ask_after = ask.checked_add(mark.ask_change_ticks)?;
        let print_ticks = [bid, ask][resting_side].checked_add(mark.price_offset_ticks)?;
        if bid_after <= 0 || ask_after <= bid_after || print_ticks <= 0 {
            return None;
        }
        let ordinary = u64::try_from(mark.ordinary_lots.unwrap_or(mark.total_lots)).ok()?;
        Some(Self {
            print_ticks,
            bbo_ticks: [bid_after, ask_after],
            touch_quantities: mark.touch_quantities,
            ordinary_service_lots: mark.ordinary_lots
                .and_then(|lots| u64::try_from(lots).ok()),
            same_price_service_upper_lots: ordinary,
        })
    }
}

/// Memory support on the installed market model's channel/decay basis.
/// A successor can carry a total-quantity interval, including the open
/// geometric tail, without using an average excitation or FIFO quantity.
pub(super) struct PublicHawkesState<'a> {
    law: &'a MarketLaw,
    memory: Vec<Interval>,
}

impl<'a> PublicHawkesState<'a> {
    pub(super) fn at_cut(input: &KernelInput<'a>, work: &mut dyn SolverWork) -> Result<Self> {
        input.validate()?;
        let p = &input.law.parameters;
        for channel in &p.channels {
            work.charge(channel.marks.bins.len().saturating_add(1))?;
            validate_aggregate_quantity(&channel.marks)?;
        }
        let count = p.channels.len().saturating_mul(p.beta.len());
        reserve_solver_items::<Interval>(work, count)?;
        work.charge(count)?;
        let memory = input.memory_h.iter().flatten().copied().map(Interval::point).collect();
        Ok(Self { law: input.law, memory })
    }

    /// Apply h'_{jk}=h_{jk} exp(-β_k Δt) + 1{j=channel} β_k g(q).
    /// An absent mark means no aggregate print at the successor time.
    pub(super) fn after_event(
        &self,
        elapsed_seconds: Interval,
        trade: Option<(usize, i64, Option<i64>)>,
        work: &mut dyn SolverWork,
    ) -> Result<Self> {
        elapsed_seconds.validate()?;
        if elapsed_seconds.lower < 0.0 {
            return Err("negative public successor duration".into());
        }
        let p = &self.law.parameters;
        let kick = trade.map(|(channel, lower, upper)| -> Result<_> {
            let scale = p.channels.get(channel).ok_or("unknown Hawkes mark channel")?.mark_scale;
            if lower < 1 || upper.is_some_and(|upper| upper < lower) {
                return Err("invalid Hawkes total-quantity support".into());
            }
            let gain = |lots: i64| -> Result<Interval> {
                let quantity = Interval::from_integer(i128::from(lots));
                let scale = Interval::point(scale);
                let one = Interval::point(1.0);
                // Divide by quantity before adding, so scale+quantity
                // cannot overflow for a valid published mark scale.
                one.div_positive(one.add(scale.div_positive(quantity)?)?)?.probability()
            };
            let least = gain(lower)?.lower;
            let most = upper.map(gain).transpose()?.map_or(1.0, |bound| bound.upper);
            Ok((channel, Interval::new(least, most)?))
        }).transpose()?;

        reserve_solver_items::<Interval>(work, self.memory.len().saturating_add(p.beta.len()))?;
        work.charge(self.memory.len().saturating_add(p.beta.len()))?;
        let decay = p.beta.iter().map(|&beta| {
            PointHazards::decay_enclosure(elapsed_seconds.scale(beta)?.max(Interval::point(0.0)))
        }).collect::<Result<Vec<_>>>()?;
        let mut memory = Vec::with_capacity(self.memory.len());
        for (channel, row) in self.memory.chunks_exact(p.beta.len()).enumerate() {
            for (k, &stored) in row.iter().enumerate() {
                let decayed = stored.mul(decay[k])?;
                let next = match kick {
                    Some((source, gain)) if source == channel => decayed.add(gain.scale(p.beta[k])?)?,
                    _ => decayed,
                };
                memory.push(next.max(Interval::point(0.0)));
            }
        }
        Ok(Self { law: self.law, memory })
    }

    /// Mass fraction of a finite run or the open suffix of geometric
    /// quantities. Accumulate first successes directly so a rare finite
    /// part survives even when the complementary survival rounds to one.
    fn geometric_quantity_fraction(
        success: f64, offset: i64, length: Option<i64>, work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        let success = Interval::point(success);
        let failure = one.sub(success)?.probability()?;
        let outcomes = |mut steps: i64, work: &mut dyn SolverWork| -> Result<(Interval, Interval)> {
            let (mut survives, mut ends) = (one, zero);
            let (mut block_survives, mut block_ends) = (failure, success);
            while steps != 0 {
                work.charge(1)?;
                if steps & 1 == 1 {
                    ends = ends.add(survives.mul(block_ends)?)?.probability()?;
                    survives = survives.mul(block_survives)?.probability()?;
                }
                steps >>= 1;
                if steps != 0 {
                    block_ends = block_ends.mul(one.add(block_survives)?)?.probability()?;
                    block_survives = block_survives.square()?.probability()?;
                }
            }
            let complement = one.sub(ends)?;
            Ok((survives.clamp(complement.lower, complement.upper)?, ends))
        };
        let (reaching, _) = outcomes(offset, work)?;
        let ending = match length {
            Some(length) => outcomes(length, work)?.1,
            None => one,
        };
        reaching.mul(ending)?.probability()
    }

    /// Enclose the same validated QR-Hawkes baseline and excitation tensor
    /// used at the cut. Coefficients are stored by target and decay basis.
    fn rates(&self, features: &[Interval], work: &mut dyn SolverWork) -> Result<(Vec<Interval>, Vec<Interval>)> {
        let p = &self.law.parameters;
        let basis = p.beta.len();
        let channels = p.channels.len();
        if features.len() != self.law.features.len()
            || p.channels.iter().any(|channel| channel.weights.len() != features.len())
        {
            return Err("invalid public successor feature support".into());
        }
        let coefficients = channels.saturating_mul(basis);
        reserve_solver_items::<Interval>(work, channels.saturating_add(coefficients))?;
        work.charge(channels.saturating_mul(coefficients.saturating_add(features.len())))?;
        let zero = Interval::point(0.0);
        let one = Interval::point(1.0);
        let sigmoid = |x: f64| -> Result<Interval> {
            let e = Interval::point(-x.abs()).exp()?.probability()?;
            let denominator = one.add(e)?;
            let numerator = if x >= 0.0 { one } else { e };
            numerator.div_positive(denominator)?.probability()
        };
        let mut baseline = Vec::with_capacity(channels);
        for channel in &p.channels {
            let predictor = features.iter().zip(&channel.weights)
                .try_fold(zero, |sum, (&feature, &weight)| sum.add(feature.scale(weight)?))?;
            let lo = sigmoid(predictor.lower)?;
            let hi = sigmoid(predictor.upper)?;
            baseline.push(Interval::new(lo.lower, hi.upper)?.scale(channel.cap)?.clamp(0.0, channel.cap)?);
        }
        let mut excitation = vec![zero; coefficients];
        for (target, weights) in p.excitation.iter().enumerate() {
            let row = &mut excitation[target * basis..][..basis];
            for (source, weights) in weights.iter().enumerate() {
                for (k, &weight) in weights.iter().enumerate() {
                    row[k] = row[k].add(self.memory[source * basis + k].scale(weight)?)?.max(zero);
                }
            }
        }
        Ok((baseline, excitation))
    }
}

struct ArrivalPanel {
    sources: Vec<(Interval, Interval, Interval)>,
    survival_at_end: Interval,
}

#[derive(Clone, Copy, Default)]
struct Compensated {
    high: f64,
    low: f64,
}

impl Compensated {
    fn two_sum(a: f64, b: f64) -> Self {
        let high = a + b;
        let virtual_b = high - a;
        let low = (a - (high - virtual_b)) + (b - virtual_b);
        Self { high, low }
    }

    fn product(a: f64, b: f64) -> Self {
        let high = a * b;
        Self { high, low: a.mul_add(b, -high) }
    }

    fn difference(a: f64, b: f64) -> Self {
        Self::two_sum(a, -b)
    }

    fn add(self, other: Self) -> Self {
        let leading = Self::two_sum(self.high, other.high);
        let trailing = Self::two_sum(self.low, other.low);
        let correction = Self::two_sum(leading.low, trailing.high);
        let combined = Self::two_sum(leading.high, correction.high);
        let remainder = correction.low + trailing.low + combined.low;
        Self::two_sum(combined.high, remainder)
    }

    fn scale(self, value: f64) -> Self {
        Self::product(self.high, value).add(Self::product(self.low, value))
    }

    fn value(self) -> f64 {
        self.high + self.low
    }
}

/// A node depends on the decay parameters and its exact elapsed time.
struct HawkesTimeNode {
    time_bits: u64,
    condition_version: u64,
    decays: Vec<(f64, f64, f64)>,
    compensator: Option<Compensated>,
    survival: Option<(f64, f64)>,
}

impl HawkesTimeNode {
    fn new(beta: &[f64], time: f64) -> Self {
        let decays = beta.iter().map(|&rate| {
            let exponent = -rate * time;
            let change = exponent.exp_m1();
            let integral = if exponent == 0.0 { time } else { -change / rate };
            (exponent.exp(), integral, change)
        }).collect();
        Self { time_bits: time.to_bits(), condition_version: 0, decays, compensator: None, survival: None }
    }

    fn survival_at(&mut self, compensator: f64) -> f64 {
        if let Some((previous, survival)) = self.survival {
            let delta = compensator - previous;
            if delta == 0.0 {
                return survival;
            }
            if delta.abs() <= 0.5 && survival.is_normal() {
                let updated = survival * (-delta).exp();
                if updated.is_normal() && updated <= 1.0 {
                    self.survival = Some((compensator, updated));
                    return updated;
                }
            }
        }
        let survival = (-compensator).exp();
        self.survival = Some((compensator, survival));
        survival
    }
}

const HAWKES_TIME_NODE_SLOTS: usize = 512;
const HAWKES_CACHED_DECAY_LIMIT: usize = 16;
const HAWKES_TIME_BASIS_MAX_PANEL_KEYS: usize = 32;
const HAWKES_TIME_BASIS_MAX_PANEL_CAPACITY: usize = 512;
const HAWKES_TIME_BASIS_MAX_RETAINED_BYTES: usize = 320 * 1024;
const HAWKES_TIME_BASIS_CACHE_SLOTS: usize = 8;
const HAWKES_COMPENSATOR_INCREMENT_LIMIT: u8 = 16;
const HAWKES_TIME_BASIS_ALLOCATOR_OVERHEAD_BYTES: usize = 2 * 1024;

static HAWKES_TIME_BASIS_CACHES_IN_USE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[derive(Default)]
struct HawkesTimeBasis {
    beta: Vec<f64>,
    nodes: Vec<Option<HawkesTimeNode>>,
    node_decay_capacity: usize,
    node_allocations: usize,
    panel_order: std::collections::VecDeque<(u64, u64)>,
    panels: std::collections::HashMap<(u64, u64), Vec<(f64, f64)>>,
    panel_count: usize,
    condition: Option<(f64, Vec<f64>)>,
    condition_version: u64,
    condition_delta: Option<(Compensated, [Compensated; HAWKES_CACHED_DECAY_LIMIT])>,
    condition_updates: u8,
    cache_permitted: bool,
}

const HAWKES_TIME_BASIS_WORST_CASE_BYTES: usize =
    std::mem::size_of::<HawkesTimeBasis>()
        + HAWKES_TIME_NODE_SLOTS * std::mem::size_of::<Option<HawkesTimeNode>>()
        + HAWKES_TIME_NODE_SLOTS
            * HAWKES_CACHED_DECAY_LIMIT
            * std::mem::size_of::<(f64, f64, f64)>()
        + HAWKES_CACHED_DECAY_LIMIT * std::mem::size_of::<f64>()
        + HAWKES_CACHED_DECAY_LIMIT * std::mem::size_of::<f64>()
        + 128
            * 2
            * std::mem::size_of::<((u64, u64), Vec<(f64, f64)>)>()
        + HAWKES_TIME_BASIS_MAX_PANEL_CAPACITY * std::mem::size_of::<(f64, f64)>()
        + 64 * std::mem::size_of::<(u64, u64)>()
        + (HAWKES_TIME_NODE_SLOTS + HAWKES_TIME_BASIS_MAX_PANEL_KEYS + 8) * 32
        + HAWKES_TIME_BASIS_ALLOCATOR_OVERHEAD_BYTES;

const _: () = assert!(HAWKES_TIME_BASIS_WORST_CASE_BYTES <= HAWKES_TIME_BASIS_MAX_RETAINED_BYTES);

impl HawkesTimeBasis {
    fn for_thread() -> Self {
        let mut current = HAWKES_TIME_BASIS_CACHES_IN_USE
            .load(std::sync::atomic::Ordering::Relaxed);
        let cache_permitted = loop {
            if current >= HAWKES_TIME_BASIS_CACHE_SLOTS {
                break false;
            }
            match HAWKES_TIME_BASIS_CACHES_IN_USE.compare_exchange_weak(
                current,
                current + 1,
                std::sync::atomic::Ordering::Relaxed,
                std::sync::atomic::Ordering::Relaxed,
            ) {
                Ok(_) => break true,
                Err(updated) => current = updated,
            }
        };
        let mut basis = Self::default();
        basis.cache_permitted = cache_permitted;
        basis
    }

    fn retained_storage_bytes(&self) -> usize {
        let node_bytes = self.node_decay_capacity
            .saturating_mul(std::mem::size_of::<(f64, f64, f64)>());
        let panel_entries = std::mem::size_of::<((u64, u64), Vec<(f64, f64)>)>();
        let panel_table_bytes = self
            .panels
            .capacity()
            .saturating_mul(panel_entries)
            .saturating_mul(2)
            .saturating_add(32);
        let panel_values = self.panel_count.saturating_mul(std::mem::size_of::<(f64, f64)>());
        let condition_values = self.condition.as_ref().map_or(0, |(_, values)| {
            values
                .capacity()
                .saturating_mul(std::mem::size_of::<f64>())
        });
        std::mem::size_of::<Self>()
            .saturating_add(
                self.beta
                    .capacity()
                    .saturating_mul(std::mem::size_of::<f64>()),
            )
            .saturating_add(
                self.nodes
                    .capacity()
                    .saturating_mul(std::mem::size_of::<Option<HawkesTimeNode>>()),
            )
            .saturating_add(node_bytes)
            .saturating_add(panel_table_bytes)
            .saturating_add(panel_values)
            .saturating_add(
                self.panel_order
                    .capacity()
                    .saturating_mul(std::mem::size_of::<(u64, u64)>()),
            )
            .saturating_add(condition_values)
            .saturating_add(
                self.node_allocations
                    .saturating_add(self.panels.len())
                    .saturating_add(8)
                    .saturating_mul(32),
            )
            .saturating_add(HAWKES_TIME_BASIS_ALLOCATOR_OVERHEAD_BYTES)
    }

    fn clear_nodes(&mut self) {
        self.nodes.clear();
        self.node_decay_capacity = 0;
        self.node_allocations = 0;
    }

    fn compensator(time: f64, baseline: f64, coefficients: &[f64], node: &HawkesTimeNode) -> Compensated {
        node.decays.iter().zip(coefficients)
            .fold(Compensated::product(baseline, time), |sum, (&(_, integral, _), &coefficient)| {
                sum.add(Compensated::product(coefficient, integral))
            })
    }

    fn synchronize_condition(&mut self, beta: &[f64], baseline: f64, coefficients: &[f64]) {
        if beta.len() > HAWKES_CACHED_DECAY_LIMIT {
            self.beta.clear();
            self.clear_nodes();
            self.condition = None;
            self.condition_delta = None;
            self.condition_updates = 0;
            return;
        }
        if !self.cache_permitted {
            return;
        }
        if self.nodes.is_empty() || self.beta != beta {
            self.beta.clear();
            self.beta.extend_from_slice(beta);
            self.clear_nodes();
            self.nodes.resize_with(HAWKES_TIME_NODE_SLOTS, || None);
            self.condition = None;
            self.condition_delta = None;
            self.condition_updates = 0;
        }
        let changed = self.condition.as_ref().is_none_or(|(old_baseline, old_coefficients)| {
            *old_baseline != baseline || old_coefficients != coefficients
        });
        if !changed {
            return;
        }
        self.condition_version = self.condition_version.wrapping_add(1);
        if self.condition_version == 0 {
            self.clear_nodes();
            self.nodes.resize_with(HAWKES_TIME_NODE_SLOTS, || None);
        }
        if let Some((old_baseline, old_coefficients)) = self.condition.as_mut() {
            let full_refresh = self.condition_updates >= HAWKES_COMPENSATOR_INCREMENT_LIMIT
                || old_coefficients.len() != coefficients.len();
            self.condition_delta = (!full_refresh).then(|| {
                let mut deltas = [Compensated::default(); HAWKES_CACHED_DECAY_LIMIT];
                for (delta, (&old, &new)) in deltas.iter_mut().zip(old_coefficients.iter().zip(coefficients)) {
                    *delta = Compensated::difference(new, old);
                }
                (Compensated::difference(baseline, *old_baseline), deltas)
            });
            self.condition_updates = if full_refresh {
                0
            } else {
                self.condition_updates.saturating_add(1)
            };
            *old_baseline = baseline;
            old_coefficients.clear();
            old_coefficients.extend_from_slice(coefficients);
            return;
        }
        self.condition = Some((baseline, coefficients.to_vec()));
        self.condition_updates = 0;
    }

    fn panel_partition(
        &mut self,
        a: f64,
        b: f64,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Vec<(f64, f64)>>> {
        if !self.cache_permitted {
            return Ok(None);
        }
        let key = (a.to_bits(), b.to_bits());
        let Some(partition) = self.panels.get(&key) else {
            return Ok(None);
        };
        reserve_solver_items::<(f64, f64)>(work, partition.len())?;
        let partition = partition.clone();
        if let Some(position) = self.panel_order.iter().position(|&existing| existing == key) {
            self.panel_order.remove(position);
            self.panel_order.push_back(key);
        }
        Ok(Some(partition))
    }

    fn retain_panel_partition(&mut self, a: f64, b: f64, partition: Vec<(f64, f64)>) {
        if !self.cache_permitted
            || partition.is_empty()
            || partition.capacity() > HAWKES_TIME_BASIS_MAX_PANEL_CAPACITY
        {
            return;
        }
        let key = (a.to_bits(), b.to_bits());
        if let Some(previous) = self.panels.remove(&key) {
            self.panel_count = self.panel_count.saturating_sub(previous.capacity());
            self.panel_order.retain(|&existing| existing != key);
        }
        while self.panels.len() >= HAWKES_TIME_BASIS_MAX_PANEL_KEYS
            || self.panel_count.saturating_add(partition.capacity())
                > HAWKES_TIME_BASIS_MAX_PANEL_CAPACITY
        {
            let Some(oldest) = self.panel_order.pop_front() else {
                break;
            };
            if let Some(previous) = self.panels.remove(&oldest) {
                self.panel_count = self.panel_count.saturating_sub(previous.capacity());
            }
        }
        self.panel_count = self.panel_count.saturating_add(partition.capacity());
        self.panels.insert(key, partition);
        self.panel_order.push_back(key);
        while self.retained_storage_bytes() > HAWKES_TIME_BASIS_MAX_RETAINED_BYTES {
            let Some(oldest) = self.panel_order.pop_front() else {
                break;
            };
            if let Some(previous) = self.panels.remove(&oldest) {
                self.panel_count = self.panel_count.saturating_sub(previous.capacity());
            }
        }
    }

    fn evaluate<T>(
        &mut self,
        beta: &[f64],
        time: f64,
        baseline: f64,
        coefficients: &[f64],
        read: impl FnOnce(&HawkesTimeNode, f64) -> T,
    ) -> T {
        if !self.cache_permitted || beta.len() > HAWKES_CACHED_DECAY_LIMIT {
            let node = HawkesTimeNode::new(beta, time);
            let compensator = Self::compensator(time, baseline, coefficients, &node);
            return read(&node, (-compensator.value()).exp());
        }
        let bits = time.to_bits();
        let mixed = (bits ^ (bits >> 32)).wrapping_mul(0x9e3779b97f4a7c15);
        let index = (mixed >> (64 - HAWKES_TIME_NODE_SLOTS.ilog2())) as usize;
        let slot = &mut self.nodes[index];
        if slot.as_ref().is_none_or(|node| node.time_bits != bits) {
            let node = HawkesTimeNode::new(beta, time);
            let old_capacity = slot.as_ref().map_or(0, |old| old.decays.capacity());
            let new_capacity = node.decays.capacity();
            self.node_decay_capacity = self.node_decay_capacity - old_capacity + new_capacity;
            self.node_allocations = self.node_allocations - usize::from(old_capacity > 0)
                + usize::from(new_capacity > 0);
            *slot = Some(node);
        }
        let node = slot.as_mut().expect("the time node was installed");
        let updated = match node.compensator {
            Some(held) if node.condition_version == self.condition_version => Some(held),
            Some(held) if node.condition_version.wrapping_add(1) == self.condition_version => {
                self.condition_delta.as_ref().map(|(base, rates)| {
                    node.decays.iter().zip(rates).fold(held.add(base.scale(time)),
                        |sum, (&(_, integral, _), &rate)| sum.add(rate.scale(integral)))
                }).filter(|value| value.value().is_finite() && value.value() >= 0.0)
            }
            _ => None,
        };
        let compensator = updated.unwrap_or_else(|| {
            node.survival = None;
            Self::compensator(time, baseline, coefficients, node)
        });
        node.compensator = Some(compensator);
        node.condition_version = self.condition_version;
        let survival = node.survival_at(compensator.value());
        read(node, survival)
    }
}

thread_local! {
    // Shared by successive reviews on each worker. Only the time basis is
    // retained. Each cache has a fixed size bound and the process leases only
    // a bounded number. Every visit uses this cut's rates, carry and error checks.
    static HAWKES_TIME_BASIS: std::cell::RefCell<HawkesTimeBasis> =
        std::cell::RefCell::new(HawkesTimeBasis::for_thread());
}

impl Drop for HawkesTimeBasis {
    fn drop(&mut self) {
        if self.cache_permitted {
            HAWKES_TIME_BASIS_CACHES_IN_USE.fetch_sub(
                1,
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }
}

/// One source's first-arrival mass, first time moment and signed carry
/// moment ∫ λ S (Ψ(e^{−Bu}h) − Ψ(h)) du, with outward enclosures from
/// the competing-hazard panel bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PointIntegral {
    mass: f64,
    time: f64,
    carry: f64,
    mass_bounds: Interval,
    time_bounds: Interval,
    carry_bounds: Interval,
}

/// First-arrival integrals of one segment, by channel and touch-shift side.
#[derive(Debug, Clone)]
struct PointIntegrals {
    channels: Vec<PointIntegral>,
    shifts: [PointIntegral; 2],
    has_price: bool,
    /// Enclosure of the instantaneous carried response on this time panel.
    carry_support: Interval,
    /// A bound on the mass the point quadrature left out of any one source.
    omitted: f64,
}

impl PointIntegrals {
    /// Enforce the analytic arrival mass of the complete competing-hazard
    /// interval. Keep each source's conditional time and carry moments.
    fn conserve_arrival_mass(&mut self, arrived: f64) -> Result<()> {
        let total = self.channels.iter().chain(&self.shifts).map(|entry| entry.mass).sum();
        InventoryReview::validate_live_arrival_mass(arrived, total)?;
        let enclosed = Interval::sum(
            self.channels.iter().chain(&self.shifts).map(|entry| entry.mass_bounds),
        )?;
        if !enclosed.contains(arrived) {
            return Err("Unknown: first-arrival mass lies outside its source enclosures".into());
        }
        if total == 0.0 {
            // Keep the source enclosures. The Live difference budget charges
            // their full possible contribution even when the point integral
            // underflows to zero.
            return Ok(());
        }
        let mut correction = 0.0_f64;
        for entry in self.channels.iter_mut().chain(&mut self.shifts) {
            let mass = (entry.mass / total) * arrived;
            let time = (entry.time / total) * arrived;
            let carry = (entry.carry / total) * arrived;
            correction = correction.max((mass - entry.mass).abs());
            if !time.is_finite() || !carry.is_finite() {
                return Err("Unknown: normalized arrival moment is not finite".into());
            }
            entry.mass = mass;
            entry.time = time;
            entry.carry = carry;
            // Keep the exact integral enclosure and the normalized point
            // estimate. The distance from the estimate to either endpoint
            // is propagated into the Live action budget.
            entry.mass_bounds = entry.mass_bounds.hull(Interval::point(mass)).probability()?;
            entry.time_bounds = entry.time_bounds.hull(Interval::point(time));
            entry.carry_bounds = entry.carry_bounds.hull(Interval::point(carry));
        }
        self.omitted += correction;
        Ok(())
    }

    /// The integrals over two adjacent segments: their sum.
    fn plus(&self, other: &Self) -> Result<Self> {
        let add = |left: &PointIntegral, right: &PointIntegral| -> Result<PointIntegral> {
            Ok(PointIntegral {
                mass: left.mass + right.mass,
                time: left.time + right.time,
                carry: left.carry + right.carry,
                mass_bounds: left.mass_bounds.add(right.mass_bounds)?.probability()?,
                time_bounds: left.time_bounds.add(right.time_bounds)?,
                carry_bounds: left.carry_bounds.add(right.carry_bounds)?,
            })
        };
        Ok(Self {
            channels: self
                .channels
                .iter()
                .zip(&other.channels)
                .map(|(left, right)| add(left, right))
                .collect::<Result<Vec<_>>>()?,
            shifts: [add(&self.shifts[0], &other.shifts[0])?,
                add(&self.shifts[1], &other.shifts[1])?],
            has_price: self.has_price && other.has_price,
            carry_support: self.carry_support.hull(other.carry_support),
            omitted: self.omitted + other.omitted,
        })
    }

    fn row(&self, integral: &PointIntegral, a: f64, b: f64) -> Result<PointRow> {
        let elapsed_seconds = if integral.mass > 0.0 {
            (integral.time / integral.mass).clamp(a, b)
        } else {
            a
        };
        let elapsed_seconds_bounds = if integral.mass_bounds.lower > 0.0 {
            integral.time_bounds.div_positive(integral.mass_bounds)?
                .clamp(a, b)?
        } else {
            Interval::new(a, b)?
        };
        let carried_ticks_bounds = if integral.mass_bounds.lower > 0.0 {
            integral.carry_bounds.div_positive(integral.mass_bounds)?
                .clamp(self.carry_support.lower, self.carry_support.upper)?
        } else {
            self.carry_support
        };
        let time_moment_bounds = integral.time_bounds.hull(Interval::point(integral.time));
        Ok(PointRow {
            probability: integral.mass,
            probability_bounds: integral.mass_bounds,
            elapsed_seconds,
            elapsed_seconds_bounds,
            time_moment_bounds,
            carried_ticks_bounds: if self.has_price {
                carried_ticks_bounds.hull(Interval::point(
                    if integral.mass > 0.0 { integral.carry / integral.mass } else { 0.0 },
                ))
            } else {
                Interval::point(0.0)
            },
            price: self.has_price.then(|| {
                let held = if integral.mass > 0.0 { integral.carry / integral.mass } else { 0.0 };
                PointPrice { change_ticks: held, carried_ticks: held }
            }),
        })
    }

}

impl PointRow {
    fn with_share(mut self, share: f64) -> Result<Self> {
        if !(share.is_finite() && (0.0..=1.0).contains(&share)) {
            return Err("invalid first-arrival branch share".into());
        }
        self.probability *= share;
        self.probability_bounds = self.probability_bounds.scale(share)?.probability()?
            .hull(Interval::point(self.probability));
        self.time_moment_bounds = self.time_moment_bounds.scale(share)?
            .hull(Interval::point(self.probability * self.elapsed_seconds));
        Ok(self)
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

    fn baseline_rates(input: &KernelInput<'_>) -> Vec<f64> {
        input.law.parameters
            .channels
            .iter()
            .map(|channel| {
                let predictor: f64 = channel
                    .weights
                    .iter()
                    .zip(input.features)
                    .map(|(&weight, &feature)| weight * feature)
                    .sum();
                let logistic = if predictor >= 0.0 {
                    1.0 / (1.0 + (-predictor).exp())
                } else {
                    predictor.exp() / (1.0 + predictor.exp())
                };
                (logistic * channel.cap).clamp(0.0, channel.cap)
            })
            .collect()
    }

    fn excitation_rates(input: &KernelInput<'_>) -> Vec<Vec<f64>> {
        let parameters = &input.law.parameters;
        let channels = parameters.channels.len();
        let beta_count = parameters.beta.len();
        let mut coefficients = vec![vec![0.0_f64; beta_count]; channels];
        for (target, row) in parameters.excitation.iter().enumerate() {
            for (source, decays) in row.iter().enumerate() {
                for (decay, weight) in decays.iter().enumerate() {
                    coefficients[target][decay] = (coefficients[target][decay]
                        + input.memory_h[source][decay] * weight)
                        .max(0.0);
                }
            }
        }
        coefficients
    }

    fn new(
        baseline: Vec<f64>,
        coefficients: Vec<Vec<f64>>,
        beta: Vec<f64>,
        (shift, up_fraction): ([f64; 2], [f64; 2]),
    ) -> Option<Self> {
        if baseline
            .iter()
            .chain(coefficients.iter().flatten())
            .chain(&shift)
            .any(|value| !value.is_finite() || *value < 0.0)
            || beta.iter().any(|value| !value.is_finite() || *value <= 0.0)
        {
            return None;
        }
        let total_baseline = baseline.iter().chain(&shift).sum::<f64>();
        let total_coefficients: Vec<f64> = (0..beta.len())
            .map(|k| coefficients.iter().map(|row| row[k]).sum())
            .collect();
        if !total_baseline.is_finite() || total_coefficients.iter().any(|value| !value.is_finite()) {
            return None;
        }
        Some(Self {
            baseline,
            coefficients,
            total_baseline,
            total_coefficients,
            beta,
            shift,
            up_fraction,
        })
    }

    /// Λ(b) − Λ(a), formed directly rather than subtracting two nearly
    /// equal compensators for a short interval late in the review.
    fn compensator_increment(&self, a: f64, b: f64) -> f64 {
        let span = b - a;
        let excitation: f64 = self.beta.iter().zip(&self.total_coefficients)
            .map(|(&beta, &coefficient)| {
                let decay = beta * span;
                let exposure = if decay == 0.0 { span } else { -(-decay).exp_m1() / beta };
                coefficient * (-beta * a).exp() * exposure
            })
            .sum();
        self.total_baseline * span + excitation
    }

    fn compensator(&self, time: f64) -> f64 {
        self.compensator_increment(0.0, time)
    }

    fn survival(&self, time: f64) -> f64 {
        (-self.compensator(time)).exp()
    }

    fn survival_enclosure(&self, time: f64, work: &mut dyn SolverWork) -> Result<Interval> {
        if !(time.is_finite() && time >= 0.0) {
            return Err("invalid competing-hazard survival time".into());
        }
        let end = Interval::point(time);
        Ok(self.arrival_panel(
            Interval::point(0.0), end, end, None, None, work,
        )?.survival_at_end.probability()?)
    }

    fn carry_enclosure(&self, a: f64, b: f64, carry: Option<&[f64]>) -> Result<Interval> {
        let Some(carry) = carry else {
            return Ok(Interval::point(0.0));
        };
        if carry.len() != self.beta.len() {
            return Err("invalid carried-price basis".into());
        }
        let mut bound = Interval::point(0.0);
        for (&beta, &held) in self.beta.iter().zip(carry) {
            let exponent = Interval::point(beta)
                .mul(Interval::new(a, b)?)?
                .scale(-1.0)?;
            let decay = exponent.exp()?;
            bound = bound.add(decay.sub(Interval::point(1.0))?.scale(held)?)?;
        }
        Ok(bound)
    }

    /// Enclose each source's probability, raw first arrival-time moment,
    /// and signed price-carry moment over a panel for the frozen point hazards.
    /// This uses monotone integrand bounds and outward arithmetic,
    /// independently of the embedded Gauss–Kronrod estimate.
    fn arrival_panel_enclosures(
        &self,
        a: f64,
        b: f64,
        carry: Option<&[f64]>,
        work: &mut dyn SolverWork,
    ) -> Result<Vec<(Interval, Interval, Interval)>> {
        if !(a.is_finite() && b.is_finite() && 0.0 <= a && a <= b) {
            return Err("invalid competing-hazard panel".into());
        }
        let a = Interval::point(a);
        let b = Interval::point(b);
        let span = b.sub(a)?.max(Interval::point(0.0));
        Ok(self.arrival_panel(a, b, span, None, carry, work)?.sources)
    }

    fn arrival_panel(
        &self,
        a: Interval,
        b: Interval,
        span: Interval,
        rates: Option<(&[Interval], &[Interval])>,
        carry: Option<&[f64]>,
        work: &mut dyn SolverWork,
    ) -> Result<ArrivalPanel> {
        let zero = Interval::point(0.0);
        let channels = self.baseline.len();
        let basis = self.beta.len();
        if rates.is_some_and(|(baseline, coefficients)| {
            baseline.len() != channels || coefficients.len() != channels.saturating_mul(basis)
        }) {
            return Err("invalid enclosure dimensions for competing hazards".into());
        }
        let sources = channels.saturating_add(self.shift.len());
        let baseline = |channel: usize| rates.map_or_else(
            || Interval::point(self.baseline[channel]),
            |(baseline, _)| baseline[channel],
        );
        let coefficient = |channel: usize, k: usize| rates.map_or_else(
            || Interval::point(self.coefficients[channel][k]),
            |(_, coefficients)| coefficients[channel * basis + k],
        );
        work.charge(sources.saturating_mul(basis.saturating_add(1)))?;
        reserve_solver_items::<(Interval, Interval, Interval)>(work, sources)?;
        let time_support = Interval::new(a.lower, b.upper)?;
        reserve_solver_items::<(Interval, Interval)>(work, self.beta.len())?;
        let decays = self.beta.iter().map(|&beta| {
            let rate = Interval::point(beta);
            Ok((
                Self::decay_enclosure(rate.mul(a)?.max(Interval::point(0.0)))?,
                Self::decay_enclosure(rate.mul(b)?.max(Interval::point(0.0)))?,
            ))
        }).collect::<Result<Vec<_>>>()?;
        let bound = |clock: Interval, end: usize| -> Result<Interval> {
            let mut cumulative = Interval::point(0.0);
            for channel in 0..channels {
                cumulative = cumulative.add(clock.mul(baseline(channel))?)?;
            }
            for &shift in &self.shift {
                cumulative = cumulative.add(clock.scale(shift)?)?;
            }
            for (k, (&beta, &(left, right))) in self.beta.iter().zip(&decays).enumerate() {
                let decay = if end == 0 { left } else { right };
                let monotone_exposure = clock.mul(Interval::new(decay.lower, 1.0)?)?;
                // Avoid subtracting nearly equal numbers near zero.
                let exposure = if beta * clock.lower >= 0.125 {
                    let closed_form = Interval::point(1.0).sub(decay)?
                        .div_positive(Interval::point(beta))?;
                    monotone_exposure.clamp(closed_form.lower, closed_form.upper)?
                } else {
                    monotone_exposure
                };
                for channel in 0..channels {
                    cumulative = cumulative.add(exposure.mul(coefficient(channel, k))?)?;
                }
            }
            Self::decay_enclosure(cumulative.max(Interval::point(0.0)))
        };
        let left_survival = bound(a, 0)?;
        let right_survival = bound(b, 1)?;
        let integrated_time = span.mul(a.add(b)?.scale(0.5)?)?.max(zero);
        let mut carry_support = zero;
        if let Some(carry) = carry {
            work.charge(self.beta.len())?;
            for (&held, &(left, right)) in carry.iter().zip(&decays) {
                let decay = Interval::new(right.lower, left.upper)?;
                let moved = decay.sub(Interval::point(1.0))?.scale(held)?;
                carry_support = carry_support.add(moved)?;
            }
        }
        let mut out = Vec::with_capacity(sources);
        let mut append = |mut left: Interval, channel: Option<usize>| -> Result<()> {
            let mut right = left;
            if let Some(channel) = channel {
                for (k, &(at_a, at_b)) in decays.iter().enumerate() {
                    let gain = coefficient(channel, k);
                    left = left.add(at_a.mul(gain)?)?;
                    right = right.add(at_b.mul(gain)?)?;
                }
            }
            let minimum = right.mul(right_survival)?.lower.max(0.0);
            let maximum = left.mul(left_survival)?.upper;
            let density = Interval::new(minimum, maximum)?;
            let mass = span.mul(density)?.probability()?;
            let moment = integrated_time.mul(density)?.max(zero);
            let moment_support = mass.mul(time_support)?.max(zero);
            out.push((
                mass,
                moment.clamp(moment_support.lower, moment_support.upper)?,
                mass.mul(carry_support)?,
            ));
            Ok(())
        };
        for channel in 0..channels {
            append(baseline(channel), Some(channel))?;
        }
        for &rate in &self.shift {
            append(Interval::point(rate), None)?;
        }
        // The disjoint sources exhaust the first-arrival measure on
        // (a, b]. Its total is S(a) - S(b), independent of quadrature.
        // Constrain each component by the other sources' endpoint sums.
        let arrived = if span == zero {
            zero
        } else {
            left_survival.sub(right_survival)?.probability()?
        };
        let lower_sum = Interval::sum(out.iter().map(|(mass, _, _)| Interval::point(mass.lower)))?;
        let upper_sum = Interval::sum(out.iter().map(|(mass, _, _)| Interval::point(mass.upper)))?;
        work.charge(sources)?;
        for (mass, moment, price) in &mut out {
            let other_lower = lower_sum.sub(Interval::point(mass.lower))?.lower.max(0.0);
            let other_upper = upper_sum.sub(Interval::point(mass.upper))?.upper.max(0.0);
            let remaining = arrived.sub(Interval::new(other_lower, other_upper)?)?;
            *mass = mass.clamp(remaining.lower, remaining.upper)?;
            let moment_bound = mass.mul(time_support)?;
            *moment = moment.clamp(moment_bound.lower.max(0.0), moment_bound.upper)?;
            let price_bound = mass.mul(carry_support)?;
            *price = price.clamp(price_bound.lower, price_bound.upper)?;
        }
        Ok(ArrivalPanel { sources: out, survival_at_end: right_survival })
    }

    fn decay_enclosure(x: Interval) -> Result<Interval> {
        if x.lower < 0.0 {
            return Err("negative decay argument".into());
        }
        Interval::new(-x.upper, -x.lower)?.exp()?.probability()
    }

    /// Integrate mass, time and price against the same competing-event
    /// density. The two nonnegative carry parts share the hazard basis.
    fn integrals(
        &self,
        a: f64,
        b: f64,
        carry: Option<&[f64]>,
        work: &mut dyn SolverWork,
    ) -> Result<PointIntegrals> {
        let width = self.beta.len() + 1;
        let start = self.survival(a);
        let mut scales = vec![start; width];
        scales.extend(std::iter::repeat_n(start * b, width));
        if let Some(carry) = carry {
            let (mut gain, mut loss) = (0.0, 0.0);
            for (&beta, &held) in self.beta.iter().zip(carry) {
                let moved = held * (-beta * b).exp_m1();
                gain += moved.max(0.0);
                loss += (-moved).max(0.0);
            }
            scales.extend(std::iter::repeat_n(start * gain, width));
            scales.extend(std::iter::repeat_n(start * loss, width));
        }
        let (basis, left_out) = HAWKES_TIME_BASIS.with(|cache| {
            let mut cache = cache.borrow_mut();
            cache.synchronize_condition(&self.beta, self.total_baseline, &self.total_coefficients);
            let initial_panels = cache
                .panel_partition(a, b, work)?
                .unwrap_or_else(|| vec![(a, b)]);
            let (basis, left_out, panels) = gauss_kronrod_with_panels(
                a, b, &scales, initial_panels, work, &mut |time, values: &mut [f64]| {
                    cache.evaluate(
                        &self.beta, time, self.total_baseline, &self.total_coefficients,
                        |node, survival| {
                        let (mut gain, mut loss) = (0.0, 0.0);
                        if let Some(carry) = carry {
                            for (&(_, _, change), &held) in node.decays.iter().zip(carry) {
                                let moved = held * change;
                                gain += moved.max(0.0);
                                loss += (-moved).max(0.0);
                            }
                        }
                        for (k, weighted) in std::iter::once(survival)
                            .chain(node.decays.iter().map(|&(decay, _, _)| decay * survival))
                            .enumerate()
                        {
                            values[k] = weighted;
                            values[width + k] = time * weighted;
                            if carry.is_some() {
                                values[2 * width + k] = gain * weighted;
                                values[3 * width + k] = loss * weighted;
                            }
                        }
                        },
                    );
                },
            )?;
            cache.retain_panel_partition(a, b, panels);
            Ok::<_, String>((basis, left_out))
        })?;
        let source = |baseline: f64, coefficients: &[f64], bounds: (Interval, Interval, Interval)| {
            let integrate = |offset: usize| {
                basis[offset] * baseline
                    + coefficients.iter().zip(&basis[offset + 1..offset + width])
                        .map(|(&rate, &weight)| rate * weight)
                        .sum::<f64>()
            };
            let carry_moment = if carry.is_some() {
                integrate(2 * width) - integrate(3 * width)
            } else {
                0.0
            };
            PointIntegral {
                mass: integrate(0).max(0.0),
                time: integrate(width).max(0.0),
                carry: carry_moment,
                mass_bounds: bounds.0,
                time_bounds: bounds.1,
                carry_bounds: bounds.2,
            }
        };
        let none = vec![0.0; self.beta.len()];
        // The mass left out of a source: its rates times the basis bounds.
        let omitted_of = |baseline: f64, coefficients: &[f64]| {
            baseline * left_out[0]
                + coefficients
                    .iter()
                    .enumerate()
                    .map(|(k, &coefficient)| coefficient.abs() * left_out[k + 1])
                    .sum::<f64>()
        };
        let omitted = self
            .baseline
            .iter()
            .zip(&self.coefficients)
            .map(|(&baseline, row)| omitted_of(baseline, row))
            .chain(self.shift.iter().map(|&rate| omitted_of(rate, &none)))
            .fold(0.0, f64::max);
        let bounds = self.arrival_panel_enclosures(a, b, carry, work)?;
        let carry_support = self.carry_enclosure(a, b, carry)?;
        if bounds.len() != self.baseline.len() + self.shift.len() {
            return Err("competing-hazard enclosure has the wrong source count".into());
        }
        let mut integrals = PointIntegrals {
            channels: self
                .baseline
                .iter()
                .zip(&self.coefficients)
                .enumerate()
                .map(|(index, (&baseline, row))| source(baseline, row, bounds[index]))
                .collect(),
            shifts: [
                source(self.shift[0], &none, bounds[self.baseline.len()]),
                source(self.shift[1], &none, bounds[self.baseline.len() + 1]),
            ],
            has_price: carry.is_some(),
            carry_support,
            omitted,
        };
        let arrived = start * (-(-self.compensator_increment(a, b)).exp_m1());
        let source_count = integrals.channels.len() + integrals.shifts.len();
        let raw_total: f64 = integrals.channels.iter().chain(&integrals.shifts)
            .map(|row| row.mass).sum();
        let normalization_discrepancy = (raw_total - arrived).abs();
        let embedded_budget = source_count as f64
            * (integrals.omitted + 4.0 * f64::EPSILON * raw_total.max(arrived));
        integrals.conserve_arrival_mass(arrived)?;
        // The normalized estimate remains the point law. Its strict
        // quadrature and floating-point uncertainty is the distance to the
        // independently enclosed source mass and moments, not the embedded
        // Gauss–Kronrod difference.
        let _ = (normalization_discrepancy, embedded_budget);
        Ok(integrals)
    }
}

/// Kronrod 15-point nodes and weights on [−1, 1] with the embedded 7-point
/// Gauss weights (the standard QUADPACK qk15 rule).
const KRONROD_NODES: [f64; 8] = [
    0.991_455_371_120_812_639_206_854_697_526_329,
    0.949_107_912_342_758_524_526_189_684_047_851,
    0.864_864_423_359_769_072_789_712_788_640_926,
    0.741_531_185_599_394_439_863_864_773_280_788,
    0.586_087_235_467_691_130_294_144_845_693_013,
    0.405_845_151_377_397_166_906_606_412_076_961,
    0.207_784_955_007_898_467_600_689_403_773_245,
    0.0,
];
const KRONROD_WEIGHTS: [f64; 8] = [
    0.022_935_322_010_529_224_963_732_008_058_970,
    0.063_092_092_629_978_553_290_700_663_189_204,
    0.104_790_010_322_250_183_839_876_322_541_518,
    0.140_653_259_715_525_918_745_189_590_510_238,
    0.169_004_726_639_267_902_826_583_426_598_550,
    0.190_350_578_064_785_409_913_256_402_421_014,
    0.204_432_940_075_298_892_414_161_999_234_649,
    0.209_482_141_084_727_828_012_999_174_891_714,
];
const GAUSS_WEIGHTS: [f64; 4] = [
    0.129_484_966_168_869_693_270_611_432_679_082,
    0.279_705_391_489_276_667_901_467_771_423_780,
    0.381_830_050_505_118_944_950_369_775_488_975,
    0.417_959_183_673_469_387_755_102_040_816_327,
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
    a: f64,
    b: f64,
    scales: &[f64],
    work: &mut dyn SolverWork,
    integrand: &mut dyn FnMut(f64, &mut [f64]),
) -> Result<(Vec<f64>, Vec<f64>)> {
    let (basis, omitted, _) = gauss_kronrod_with_panels(
        a, b, scales, vec![(a, b)], work, integrand,
    )?;
    Ok((basis, omitted))
}

fn gauss_kronrod_with_panels(
    a: f64,
    b: f64,
    scales: &[f64],
    mut panels: Vec<(f64, f64)>,
    work: &mut dyn SolverWork,
    integrand: &mut dyn FnMut(f64, &mut [f64]),
) -> Result<(Vec<f64>, Vec<f64>, Vec<(f64, f64)>)> {
    let dimension = scales.len();
    if !(a.is_finite() && b.is_finite() && a <= b) {
        return Err("invalid point quadrature segment".into());
    }
    if scales.iter().any(|&scale| !scale.is_finite() || scale < 0.0) {
        return Err("invalid point quadrature integrand scale".into());
    }
    let mut total = vec![0.0; dimension];
    let mut omitted = vec![0.0; dimension];
    if a == b {
        return Ok((total, omitted, Vec::new()));
    }
    let rounding = KRONROD_NODES.len() as f64 * 2.0 * f64::EPSILON;
    let floor = f64::MIN_POSITIVE / f64::EPSILON;
    let resolution = |total: f64| floor.max(f64::EPSILON * total.abs());
    panels.sort_by(|left, right| left.0.total_cmp(&right.0));
    let mut expected_left = a;
    for &(left, right) in &panels {
        if left.to_bits() != expected_left.to_bits() || !(right > left && right <= b) {
            panels = vec![(a, b)];
            break;
        }
        expected_left = right;
    }
    if expected_left.to_bits() != b.to_bits() {
        panels = vec![(a, b)];
    }
    let mut completed_panels = Vec::with_capacity(panels.len());
    let mut values = vec![0.0; dimension];
    let mut kronrod = vec![0.0; dimension];
    let mut gauss = vec![0.0; dimension];
    let mut magnitude = vec![0.0; dimension];
    let mut kronrod_bounds = vec![Interval::point(0.0); dimension];
    let abs_upper = |bound: Interval| bound.lower.abs().max(bound.upper.abs());
    while let Some((left, right)) = panels.pop() {
        // The whole panel below the result's resolution: nothing to split.
        if (0..dimension)
            .all(|component| (right - left) * scales[component] <= resolution(total[component]))
        {
            for component in 0..dimension {
                let width = Interval::point(right).sub(Interval::point(left))?;
                let bound = width.scale(scales[component])?.upper;
                omitted[component] = Interval::point(omitted[component])
                    .add(Interval::point(bound))?
                    .upper;
            }
            completed_panels.push((left, right));
            continue;
        }
        work.charge(2 * KRONROD_NODES.len() - 1)?;
        let center = left.midpoint(right);
        let half = (right - left) / 2.0;
        kronrod.fill(0.0);
        kronrod_bounds.fill(Interval::point(0.0));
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
                    kronrod_bounds[component] =
                        kronrod_bounds[component].add(Interval::point(weight).scale(value)?)?;
                    magnitude[component] += weight * value.abs();
                    if let Some(gauss_weight) = gauss_weight {
                        gauss[component] += gauss_weight * value;
                    }
                }
            }
        }
        let relative = (0..dimension).all(|component| {
            (kronrod[component] - gauss[component]).abs()
                <= rounding * magnitude[component].max(scales[component])
        });
        let resolved = (0..dimension).all(|component| {
            half * (kronrod[component] - gauss[component]).abs() <= resolution(total[component])
        });
        if relative || resolved || center <= left || center >= right {
            for component in 0..dimension {
                let rounded_total = total[component] + half * kronrod[component];
                // Enclose the weighted samples at the stored nodes and weights.
                // The embedded difference below is a heuristic remainder indicator.
                let panel = kronrod_bounds[component].scale(half)?;
                let exact_total = Interval::point(total[component]).add(panel)?;
                let rounding_error = abs_upper(exact_total.sub(Interval::point(rounded_total))?);
                let mut error = Interval::point(omitted[component])
                    .add(Interval::point(rounding_error))?;
                if !relative {
                    let embedded = half * (kronrod[component] - gauss[component]).abs();
                    error = error.add(Interval::point(embedded))?;
                }
                omitted[component] = error.upper;
                total[component] = rounded_total;
            }
            completed_panels.push((left, right));
        } else {
            panels.push((center, right));
            panels.push((left, center));
        }
    }
    completed_panels.sort_by(|left, right| left.0.total_cmp(&right.0));
    Ok((total, omitted, completed_panels))
}

/// A public aggregate channel describes one notification at one price.
fn validate_aggregate_quantity(marks: &crate::joint::hawkes::MarkLaw) -> Result<()> {
    if marks
        .bins
        .iter()
        .any(|bin| bin.offset != 0 && bin.probability > 0.0)
        || (marks.tail_offset != 0 && marks.tail_probability > 0.0)
    {
        return Err("Unknown: aggregate quantity law has unsupported price offsets".into());
    }
    let total_weight = Interval::sum(
        marks
            .bins
            .iter()
            .map(|bin| Interval::point(bin.probability))
            .chain(std::iter::once(Interval::point(marks.tail_probability))),
    )?;
    if total_weight.lower <= 0.0 {
        return Err("Unknown: aggregate quantity law lacks positive total weight".into());
    }
    Ok(())
}

#[cfg(test)]
mod truncation_term_tests {
    use super::{joint_moved, receipts_gap, terminal_flight_gap};

    /// (4) on a closed form. An order of `count` lots in a Cancel flight of
    /// d seconds: fills of one lot at rate f, a receding own-side change at
    /// rate r. The Keep law stops filling at the change, the order in
    /// flight fills to d. The total variation of the two laws of the lots
    /// filled is at most the probability of a change inside the flight,
    /// whatever `count`; the bound multiplied by `count` was not needed.
    #[test]
    fn terminal_flight_laws_differ_by_the_receding_paths_alone() {
        let poisson =
            |mean: f64, k: usize| (0..k).fold((-mean).exp(), |p, i| p * mean / (i + 1) as f64);
        for (count, f, r, d) in [
            (1_usize, 3.0, 2.0, 0.5),
            (8, 40.0, 2.0, 0.5),
            (128, 400.0, 0.7, 0.3),
            (128, 400.0, 30.0, 0.3),
        ] {
            // Lots filled, capped at count: to d (in flight), and to the
            // sooner of d and the change (Keep).
            let capped = |mean: f64| {
                let mut law: Vec<f64> = (0..count).map(|k| poisson(mean, k)).collect();
                law.push((1.0 - law.iter().sum::<f64>()).max(0.0));
                law
            };
            let flight = capped(f * d);
            let steps = 20_000;
            let mut keep: Vec<f64> = flight.iter().map(|p| p * (-r * d).exp()).collect();
            for step in 0..steps {
                let (a, b) = (
                    d * step as f64 / steps as f64,
                    d * (step + 1) as f64 / steps as f64,
                );
                let weight = (-r * a).exp() - (-r * b).exp();
                for (slot, p) in keep.iter_mut().zip(capped(f * 0.5 * (a + b))) {
                    *slot += weight * p;
                }
            }
            let variation = 0.5
                * flight
                    .iter()
                    .zip(&keep)
                    .map(|(a, b)| (a - b).abs())
                    .sum::<f64>();
            let receded = 1.0 - (-r * d).exp();
            let bound = terminal_flight_gap(receded, 0.0, 1.0, 0.0);
            assert_eq!(bound, receded);
            assert!(
                variation <= bound + 1e-9,
                "count {count}: {variation} > {bound}"
            );
            assert!(variation > 0.0);
        }
        // The share answered at the flight's start has its own receded mass
        // taken off, and the reads' error counts on both reads.
        assert_eq!(terminal_flight_gap(0.3, 0.2, 0.5, 0.01), 0.3 - 0.1 + 0.01);
        assert_eq!(terminal_flight_gap(0.1, 0.2, 1.0, 0.0), 0.0);
    }

    /// (5b): the receipts' law ρ·R thinned as R is lies within ρ times R's
    /// largest skipped rise of the unthinned ρ·R.
    #[test]
    fn rejected_receipts_scale_the_clock_discretization() {
        let clock: Vec<(f64, f64)> = (1..=60)
            .map(|i| (0.001 * i as f64, 1.0 - (-0.07 * i as f64).exp()))
            .collect();
        let kept: Vec<(f64, f64)> = clock
            .iter()
            .copied()
            .filter(|point| (point.0 * 1000.0).round() as usize % 7 == 0)
            .collect();
        let read = |law: &[(f64, f64)], t: f64| {
            law.iter()
                .rev()
                .find(|point| point.0 <= t)
                .map_or(0.0, |point| point.1)
        };
        let gap = |share: f64| {
            clock
                .iter()
                .map(|point| share * (point.1 - read(&kept, point.0)))
                .fold(0.0, f64::max)
        };
        let discretization = gap(1.0);
        assert!(discretization > 0.0);
        for share in [0.0, 0.004, 0.25, 1.0] {
            assert!(
                (gap(share) - receipts_gap(discretization, share)).abs() <= 1e-15,
                "share {share}"
            );
        }
        assert_eq!(receipts_gap(discretization, 1.5), discretization);
    }

    /// (8) against the largest distance any admissible move makes on a
    /// small step: rows of mass π with bucket starts, a move m (m_r ≤ π_r,
    /// Σ m_r ≤ ρ̄ + ρ_c) between rows and the rejected branch, each row
    /// away from the initial entry at v with any probability up to one once
    /// its bucket has started, the rejected branch with F_rej(v).
    #[test]
    fn joint_law_moves_only_what_left_the_initial_entry() {
        let rows = [(0.5, 0.0), (0.3, 0.2), (0.2, 1.5)];
        for joint in [0.04, 0.35, 0.9] {
            for (v, received) in [
                (1e-9, 0.0),
                (0.1, 0.0),
                (0.1, 0.4),
                (0.5, 0.4),
                (2.0, 0.4),
                (2.0, 1.0),
                (1e-9, 1.0),
            ] {
                let started: f64 = rows.iter().filter(|row| row.1 < v).map(|row| row.0).sum();
                // The worst move puts its mass on started rows first
                // (distance 1), the rest on the others (distance F_rej).
                let on_started = f64::min(joint, started);
                let worst = on_started + (joint - on_started).min(1.0 - started) * received;
                let bound = joint_moved(joint, started, received);
                assert!(
                    worst <= bound + 1e-15,
                    "joint {joint} v {v}: {worst} > {bound}"
                );
                assert!(bound <= joint);
            }
        }
        // v → 0 before any receipt: nothing has left the initial entry.
        assert_eq!(joint_moved(0.04, 0.0, 0.0), 0.0);
        // Every row started, or every receipt come: the whole of it.
        assert_eq!(joint_moved(0.04, 1.0, 0.0), 0.04);
        assert_eq!(joint_moved(0.04, 0.0, 1.0), 0.04);
    }
}

#[cfg(test)]
mod cycle_row_tests {
    use super::{
        ContinuationLot, QueueContinuationRemoval, QueueEventRow, ServicePmf, cycle_branch,
        queue_continuation,
    };

    fn row(
        probability: f64,
        elapsed: f64,
        change: f64,
        carried: f64,
        trade: Option<(i8, usize)>,
        touch_changed: bool,
        shift: Option<(i8, bool)>,
    ) -> QueueEventRow {
        QueueEventRow {
            probability,
            elapsed_seconds: elapsed,
            support_upper_seconds: f64::INFINITY,
            price_change_ticks: change,
            carried_ticks: carried,
            trade,
            touch_changed,
            shift,
        }
    }

    /// The tables of `rows` under a Poisson step law of total rate 4/s:
    /// every row's density is its probability times rate·e^{−rate·t}.
    fn solved_under_poisson(
        rows: &[QueueEventRow],
        in_flight_seconds: f64,
        pmfs: &[ServicePmf],
        impacts: &[ServicePmf],
        abs: &[ServicePmf],
        removal: &QueueContinuationRemoval,
    ) -> super::QueueContinuationLaw {
        let rate = 4.0;
        let survival = |t: f64| (-rate * t).exp();
        let density = |t: f64, out: &mut Vec<super::CalendarPiece>| -> crate::Result<()> {
            for (index, row) in rows.iter().enumerate() {
                out.push(super::CalendarPiece {
                    row: index,
                    mass: row.probability * rate * (-rate * t).exp(),
                    seconds: t,
                    change_ticks: row.price_change_ticks,
                    carried_ticks: row.carried_ticks,
                });
            }
            Ok(())
        };
        let time = super::StepTimeLaw {
            source: None,
            scale: 1.0 / rate,
            horizon: f64::INFINITY,
            rate_bound: rate,
            change_bound: 2.0,
            survival: &survival,
            density: &density,
            atoms: Vec::new(),
        };
        let mut work = usize::MAX / 4;
        queue_continuation(
            rows,
            &time,
            in_flight_seconds,
            false,
            pmfs,
            impacts,
            abs,
            removal,
            None,
            &mut work,
        )
        .unwrap()
    }

    /// A Cancel flight read at the means of a thinned answer law against
    /// the same flight read at every sample of the full law: the fills,
    /// their price change, the ends' time moment and the front's time
    /// differ by at most `FlightMoment`, position 0 by nothing.
    #[test]
    fn a_flight_read_at_the_means_is_within_its_moment_bound() {
        use super::super::model::AnswerMass;
        let rows = [
            row(0.08, 0.30, -1.0, 0.0, None, true, Some((1, false))),
            row(0.07, 0.25, 1.0, 0.0, None, true, Some((-1, true))),
            row(0.20, 0.10, 0.0, 0.2, Some((-1, 1)), false, None),
            row(0.20, 0.05, 0.0, -0.1, Some((1, 0)), false, None),
            row(0.45, 0.50, 0.25, 0.0, None, false, None),
        ];
        let pmfs = vec![
            ServicePmf {
                zero: 0.2,
                bins: vec![(1, 2, 0.15), (3, 5, 0.1)],
                tail: Some((6, 0.1, 0.5)),
            },
            ServicePmf {
                zero: 0.1,
                bins: vec![(1, 1, 0.3), (2, 4, 0.1)],
                tail: Some((5, 0.15, 0.6)),
            },
        ];
        let impacts: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 }))
            .collect();
        let abs: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 }))
            .collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4],
            ahead_odds: 1.5,
            level_lots: [8, 10],
            own_lots: 3,
            position_limits: [12, 12],
        };
        let solved = solved_under_poisson(&rows, 0.3, &pmfs, &impacts, &abs, &removal);
        let windows = &solved.windows;
        assert!(windows.len() > 3 && windows[0] == 0.0);
        // The full law: 480 samples between 3 ms and 0.25 s, 2 % of them
        // never answered. Thinned: every 24 samples one mass.
        let full: Vec<AnswerMass> = {
            let mut times: Vec<f64> = (0..480_u64)
                .map(|index| {
                    let u = (index.wrapping_mul(2_654_435_761) % 1_000_003) as f64 / 1_000_003.0;
                    (0.003 - 0.04 * (1.0 - 0.998 * u).ln()).min(0.25)
                })
                .collect();
            times.sort_by(f64::total_cmp);
            times
                .into_iter()
                .map(|seconds| AnswerMass {
                    seconds,
                    mean_seconds: seconds,
                    variance: 0.0,
                    mass: 0.98 / 480.0,
                })
                .collect()
        };
        let thinned: Vec<AnswerMass> = full
            .chunks(24)
            .map(|group| {
                let mass: f64 = group.iter().map(|answer| answer.mass).sum();
                let mean = group
                    .iter()
                    .map(|answer| answer.mass * answer.seconds)
                    .sum::<f64>()
                    / mass;
                let variance = group
                    .iter()
                    .map(|answer| answer.mass * (answer.seconds - mean).powi(2))
                    .sum::<f64>()
                    / mass;
                AnswerMass {
                    seconds: group[group.len() - 1].seconds,
                    mean_seconds: mean,
                    variance,
                    mass,
                }
            })
            .collect();
        let count = 3;
        let settled = windows[windows.len() - 1].max(0.25);
        for table in &solved.sides {
            let exact =
                super::cancel_flight(table, windows, &full, 0.25, count, settled, false).unwrap();
            let read = super::cancel_flight(table, windows, &thinned, 0.25, count, settled, false)
                .unwrap();
            let moment = super::FlightMoment::of(table, windows, &thinned, count).unwrap();
            assert_eq!(
                super::FlightMoment::of(table, windows, &full, count).unwrap(),
                super::FlightMoment::exact(count)
            );
            assert!((exact.alive - 0.02).abs() < 1e-12 && (read.alive - exact.alive).abs() < 1e-12);
            for i in 0..=count {
                let rounding = 1e-13;
                let pairs = [
                    (read.answered[i] - exact.answered[i], moment.fills[i]),
                    (
                        read.answered_mark[i] - exact.answered_mark[i],
                        moment.mark[i],
                    ),
                    (
                        read.answered_seconds[i] - exact.answered_seconds[i],
                        moment.seconds[i],
                    ),
                    (read.occupied[i] - exact.occupied[i], moment.occupied[i]),
                ];
                for (kind, (apart, bound)) in pairs.into_iter().enumerate() {
                    assert!(
                        apart.abs() <= bound + rounding,
                        "position {i} kind {kind}: {apart:e} past {bound:e}"
                    );
                    if i == 0 {
                        assert_eq!(bound, 0.0);
                    }
                }
            }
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
            ServicePmf {
                zero: 0.2,
                bins: vec![(1, 2, 0.15), (3, 5, 0.1)],
                tail: Some((6, 0.1, 0.5)),
            },
            ServicePmf {
                zero: 0.1,
                bins: vec![(1, 1, 0.3), (2, 4, 0.1)],
                tail: Some((5, 0.15, 0.6)),
            },
        ];
        let impacts: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 }))
            .collect();
        let abs: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 }))
            .collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4],
            ahead_odds: 1.5,
            level_lots: [8, 10],
            own_lots: 3,
            position_limits: [40, 40],
        };
        let solved = solved_under_poisson(&rows, 0.3, &pmfs, &impacts, &abs, &removal);
        let mut checked = 0;
        for side in &solved.sides {
            let nodes = side.window_nodes;
            assert!(nodes > 0 && !side.reads.is_empty());
            for (measure, reads) in &side.reads {
                let tables = side.tables(*measure).unwrap();
                let cut = pmfs[*measure].weighted(|k| 1.0 / (1.0 + k as f64));
                for x in 1..=reads.positions as i64 {
                    for table in 0..tables.len() {
                        let Some(slot) = super::BinReads::slot(table, nodes) else {
                            continue;
                        };
                        for law in [&cut, &impacts[*measure]] {
                            let direct = law.convolve(&tables[table], x, x - 1).unwrap();
                            assert_eq!(
                                reads.convolve(law, slot, x).to_bits(),
                                direct.to_bits(),
                                "x {x} table {table}"
                            );
                            assert_eq!(
                                side.convolve(*measure, tables, law, table, x)
                                    .unwrap()
                                    .to_bits(),
                                direct.to_bits()
                            );
                            checked += 1;
                        }
                    }
                }
            }
        }
        assert!(checked > 1000, "{checked}");
    }

    /// The cover a law's readers ask for and what a replacing law takes
    /// over: asked positions are owed until a solve to them starts, a law
    /// built with them in its limits covers them from its first solve, and
    /// a law of the same table inherits the solved table itself.
    #[test]
    fn asked_cover_is_owed_until_a_solve_starts_and_is_inherited() {
        let rows = vec![
            row(0.08, 0.30, -1.0, 0.0, None, true, Some((1, false))),
            row(0.07, 0.25, 1.0, 0.0, None, true, Some((-1, true))),
            row(0.20, 0.10, 0.0, 0.2, Some((-1, 0)), false, None),
            row(0.20, 0.05, 0.0, -0.1, Some((1, 0)), false, None),
            row(0.45, 0.50, 0.25, 0.0, None, false, None),
        ];
        let pmfs = vec![ServicePmf {
            zero: 0.2,
            bins: vec![(1, 2, 0.15), (3, 5, 0.1)],
            tail: Some((6, 0.1, 0.5)),
        }];
        let impacts: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 }))
            .collect();
        let abs: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 }))
            .collect();
        let removal = |limits: [i64; 2]| QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4],
            ahead_odds: 1.5,
            level_lots: [8, 10],
            own_lots: 3,
            position_limits: limits,
        };
        let law = |limits: [i64; 2], rows: &[QueueEventRow]| super::QueueServiceLaw {
            market_parameters_sha256: "market".into(),
            expected_seconds: 0.2,
            events: rows.to_vec(),
            time: super::QueueTimeLaw {
                decays: Vec::new(),
                rate: 1.0,
                excitation: Vec::new(),
                normalization: 1.0,
                horizon: 1.0,
                carried_decays: Vec::new(),
                carried_base: 0.0,
                carried: Vec::new(),
                price_response_version_sha256: "0".repeat(64),
                rows: Vec::new(),
            },
            marked_service: None,
            in_flight_seconds: 0.3,
            removal: removal(limits),
            calendar: Default::default(),
            continuation: Default::default(),
        };
        // What `solve_queue_continuation` does with the law's slot.
        let solve = |law: &super::QueueServiceLaw, need: [i64; 2]| {
            let limits =
                std::array::from_fn(|side| law.removal.position_limits[side].max(need[side]));
            let solved = solved_under_poisson(
                &law.events,
                law.in_flight_seconds,
                &pmfs,
                &impacts,
                &abs,
                &removal(limits),
            );
            law.continuation
                .install(std::sync::Arc::new(solved), limits)
        };
        let first = law([12, 12], &rows);
        assert_eq!(first.requested_positions(), [0, 0]);
        assert_eq!(first.covered_positions(), None);
        assert!(first.cover_owed(0, 5) && first.cover_owed(1, 30));
        let shallow = solve(&first, [0, 0]);
        assert_eq!(first.attempted_positions(), [12, 12]);
        assert_eq!(first.covered_positions(), Some([12, 12]));
        assert!(!first.cover_owed(0, 12) && first.cover_owed(0, 13) && first.cover_owed(1, 30));
        assert!(!first.cover_requested());
        // A reader asks deeper on the bid: owed and pending until the
        // solve to it starts.
        first.continuation.request([0, 30]);
        assert_eq!(first.requested_positions(), [0, 30]);
        assert!(first.cover_requested() && first.cover_owed(1, 30) && !first.cover_owed(0, 12));
        let deep = solve(&first, first.requested_positions());
        assert!(deep.sides[1].covers(30) && !first.cover_requested() && !first.cover_owed(1, 30));
        assert!(first.cover_owed(1, 31));
        assert_eq!(first.covered_positions(), Some([12, 30]));
        // The deeper table agrees bit for bit with the shallower one on the
        // positions both hold: what `inherit_cover` rests on.
        for (side, (a, b)) in shallow.sides.iter().zip(&deep.sides).enumerate() {
            for x in 1..=12 {
                for table in 0..super::WINDOWS {
                    assert_eq!(
                        a.value(table, x).unwrap().to_bits(),
                        b.value(table, x).unwrap().to_bits(),
                        "side {side} x {x} table {table}"
                    );
                }
            }
        }
        // A law replacing it with other rows takes the asked depth only;
        // built with it in its limits, its first solve covers it.
        let mut other_rows = rows.clone();
        other_rows[4].elapsed_seconds = 0.6;
        let asked = first.requested_positions();
        let next = law(std::array::from_fn(|side| asked[side].max(12)), &other_rows);
        assert!(!next.same_table(&first) && !next.inherit_cover(&first));
        assert_eq!(next.requested_positions(), [0, 30]);
        assert_eq!(next.covered_positions(), None);
        assert!(next.cover_requested());
        let solved = solve(&next, [0, 0]);
        assert!(solved.sides[1].covers(30) && !next.cover_requested() && !next.cover_owed(1, 30));
        // A law of the same table (only its limits differ) takes the table.
        let same = law([20, 20], &rows);
        assert!(same.same_table(&first) && same.inherit_cover(&first));
        assert_eq!(same.covered_positions(), Some([12, 30]));
        assert_eq!(same.requested_positions(), [0, 30]);
        assert!(std::sync::Arc::ptr_eq(
            &same.continuation.get().unwrap(),
            &deep
        ));
        assert!(same.cover_owed(0, 13) && !same.cover_owed(1, 30));
    }

    /// Every class of first row against the whole tables: the rows'
    /// branches mix into the cycle the tables give (`whole_by_row`,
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
            ServicePmf {
                zero: 0.2,
                bins: vec![(1, 2, 0.15), (3, 5, 0.1)],
                tail: Some((6, 0.1, 0.5)),
            },
            ServicePmf {
                zero: 0.1,
                bins: vec![(1, 1, 0.3), (2, 4, 0.1)],
                tail: Some((5, 0.15, 0.6)),
            },
        ];
        let impacts: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 }))
            .collect();
        let abs: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 }))
            .collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4],
            ahead_odds: 1.5,
            level_lots: [8, 10],
            own_lots: 3,
            position_limits: [24, 24],
        };
        let solved = solved_under_poisson(&rows, 0.0, &pmfs, &impacts, &abs, &removal);
        let (queue, lots) = (5_i64, 3_usize);
        // A Cancel flight settled at 0.3 s, answered in full: per front
        // position its fills, their price change and their times.
        let flight = super::Flight {
            answered: vec![1.0, 0.35, 0.30, 0.25, 0.0],
            answered_mark: vec![0.0, 0.03, 0.06, 0.09, 0.0],
            open: vec![0.0; 5],
            open_mark: vec![0.0; 5],
            occupied: vec![0.02, 0.006, 0.005, 0.004, 0.0],
            alive: 0.0,
            later: vec![0.0; 5],
            later_mark: vec![0.0; 5],
            remaining: vec![0.0; 5],
            answered_abs: vec![0.0; 5],
            open_abs: vec![0.0; 5],
            later_abs: vec![0.0; 5],
            answered_seconds: vec![0.02, 0.008, 0.007, 0.006, 0.0],
            window: vec![1.0, 0.40, 0.35, 0.30, 0.0],
            window_mark: vec![0.0, 0.03, 0.06, 0.09, 0.0],
        };
        // What the reads leave open, per front position: the rows' bounds
        // mix into the whole cycle's as the variations do.
        let moment = super::FlightMoment {
            fills: vec![0.0, 0.004, 0.003, 0.002, 0.0],
            mark: vec![0.0, 0.001, 0.002, 0.003, 0.0],
            seconds: vec![0.0, 0.0004, 0.0003, 0.0002, 0.0],
            occupied: vec![0.0, 0.0002, 0.0001, 0.0001, 0.0],
        };
        let margins = [0.0, 1.0, 1.1, 1.25];
        for side in [-1_i8, 1] {
            let table = &solved.sides[usize::from(side > 0)];
            let by_row = table.limit.as_ref().unwrap();
            for x in 1..=20 {
                let whole = table.lot(x).unwrap();
                assert!(
                    whole.fill > 0.0 && whole.fill < 1.0 && whole.recede > 0.0 && whole.mark != 0.0
                );
                // The rows' parts of the whole law (each its probability
                // times the lot's law given that first row) sum to it.
                let mut mixed = ContinuationLot::default();
                for index in 0..rows.len() {
                    mixed.add(&by_row.whole_by_row(index, x).unwrap(), 1.0);
                }
                for (name, ours, theirs) in [
                    ("W", mixed.fill, whole.fill),
                    ("C", mixed.mark, whole.mark),
                    ("F", mixed.fill_seconds, whole.fill_seconds),
                    ("D", mixed.rest_seconds, whole.rest_seconds),
                    ("R", mixed.recede, whole.recede),
                    ("C_R", mixed.recede_mark, whole.recede_mark),
                    ("S_R", mixed.recede_seconds, whole.recede_seconds),
                ] {
                    assert!(
                        (ours - theirs).abs() <= 1e-11 * theirs.abs().max(1.0),
                        "side {side} x {x} {name}: {ours} vs {theirs}"
                    );
                }
            }
            let steps = |row: Option<usize>| -> Vec<ContinuationLot> {
                (1..=lots as i64)
                    .map(|j| match row {
                        Some(index) => {
                            let mut lot = ContinuationLot::default();
                            lot.add(
                                &by_row.whole_by_row(index, queue + j).unwrap(),
                                1.0 / rows[index].probability,
                            );
                            lot
                        }
                        None => table.lot(queue + j).unwrap(),
                    })
                    .collect()
            };
            let moment = super::FlightMoment::exact(lots as usize);
            let whole = cycle_branch(1.0, &steps(None), &flight, &moment, 0.3, 0.7, 1.3, &margins);
            let branches: Vec<_> = (0..rows.len())
                .map(|index| {
                    cycle_branch(
                        rows[index].probability,
                        &steps(Some(index)),
                        &flight,
                        &moment,
                        0.3,
                        0.7,
                        1.3,
                        &margins,
                    )
                })
                .collect();
            let mix = |field: &dyn Fn(&super::CycleRow) -> f64| {
                branches
                    .iter()
                    .map(|row| row.probability * field(row))
                    .sum::<f64>()
            };
            let close =
                |ours: f64, theirs: f64| (ours - theirs).abs() <= 1e-12 * theirs.abs().max(1.0);
            assert!(
                close(mix(&|row| row.profit), whole.profit),
                "side {side} profit"
            );
            assert!(
                close(mix(&|row| row.requests), whole.requests),
                "side {side} requests"
            );
            assert!(
                close(mix(&|row| row.capital_seconds), whole.capital_seconds),
                "side {side} capital"
            );
            for k in 0..=lots {
                assert!(
                    close(mix(&|row| row.ended[k]), whole.ended[k]),
                    "side {side} ended {k}"
                );
                assert!(
                    close(mix(&|row| row.holding[k]), whole.holding[k]),
                    "side {side} holding {k}"
                );
                assert!(
                    close(mix(&|row| row.flight_fills[k]), whole.flight_fills[k]),
                    "side {side} flight fills {k}"
                );
            }
            // The ends' time moments by entry: each kind of end reads its
            // own time moment (S_R, and D − F − S_R for the improving
            // ends), so they mix as the masses do.
            for k in 0..=lots {
                assert!(
                    close(mix(&|row| row.ended_seconds[k]), whole.ended_seconds[k]),
                    "side {side} ended seconds {k}"
                );
            }
            // The cycle's ends are one law (#407 P0 A: the joint law of its
            // end and its fills), every branch's too.
            for row in branches.iter().chain([&whole]) {
                let mass: f64 = row.ended.iter().sum();
                assert!(
                    (mass - 1.0).abs() <= 1e-12,
                    "side {side}: ends of mass {mass}"
                );
                assert!(
                    row.ended
                        .iter()
                        .chain(&row.ended_seconds)
                        .chain(&row.holding)
                        .all(|value| *value >= 0.0)
                );
            }
            // E[σ] = Σ_k E[σ; F = k]: the Keep phase's end, then the flight
            // to its answer or to the last lot's fill.
            let duration: f64 = whole.ended_seconds.iter().sum();
            assert!(
                duration > 0.0 && duration.is_finite(),
                "side {side} duration {duration}"
            );
        }
    }

    /// The greedy allocation is the least total over every joint law of
    /// the support (`ReferenceCycle::worst`), against random feasible ones:
    /// rows' accepted masses, the rejected share inside its support and its
    /// receipts any part of the settlement clock of that mass.
    #[test]
    fn the_greedy_allocation_is_the_least() {
        use super::{
            CycleRow, FirstReviewMeasure, FirstReviewTimeLaw, FlightSlack, PostDelay,
            QueueTimeRow, ReferenceCycle, RejectionLaw,
        };
        let branch = |probability: f64| CycleRow {
            probability,
            ended: vec![0.5, 0.5],
            ended_seconds: vec![0.5, 0.5],
            holding: vec![1.0, 0.0],
            profit: 0.0,
            requests: 1.0,
            capital_seconds: 0.0,
            flight: FlightSlack::default(),
            flight_fills: vec![0.0; 2],
            thinned: FlightSlack::default(),
            thinned_fills: vec![0.0; 2],
            unanswered: 0.0,
        };
        let cycle = ReferenceCycle {
            side: 1,
            first_review_time: FirstReviewTimeLaw {
                rate: 0.0,
                excitation: Vec::new(),
                decays: Vec::new(),
                normalization: 1.0,
                rows: [0.2, 0.3, 0.5]
                    .into_iter()
                    .map(|probability| FirstReviewMeasure {
                        probability,
                        support_upper_seconds: 0.0,
                        time_row: QueueTimeRow {
                            lower_seconds: 0.0,
                            baseline: 0.0,
                            coefficients: Vec::new(),
                            change_ticks: 0.0,
                            carried_ticks: 0.0,
                            atom: probability,
                        },
                    })
                    .collect(),
            },
            receipt_thinning: 0.0,
            receipt_resolution: 0.0,
            split_fee_width: 0.0,
            rows: vec![branch(0.2), branch(0.3), branch(0.5)],
            rejection: RejectionLaw {
                share: super::Interval::new(0.1, 0.45).unwrap(),
                clock: vec![(0.0, 0.1, 0.3), (0.1, 0.4, 0.3), (0.4, 1.5, 0.4)],
                tail: (0.0, 1.5, None),
                fixed: false,
                margin: 1.0,
            },
            review_seconds: 1.0,
            post: PostDelay {
                seconds: (0.0, 0.0),
                widened: 0.0,
                last: 0.0,
                never: 0.0,
            },
            unanswered: 0.0,
            cancel_resolution: 0.0,
            truncated: Vec::new(),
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
            let greedy = cycle
                .worst(&accepted, rejected, per_second, 0.0, &mut work)
                .unwrap();
            let total = |accepted_mass: &[f64], rejected_mass: f64, seconds: f64| -> f64 {
                accepted_mass
                    .iter()
                    .zip(&accepted)
                    .map(|(mass, value)| mass * value.1)
                    .sum::<f64>()
                    + rejected_mass * rejected.1
                    + per_second * seconds
            };
            let least = total(&greedy.accepted, greedy.rejected, greedy.rejected_seconds);
            let rejected_mass: f64 = cycle
                .rows
                .iter()
                .zip(&greedy.accepted)
                .map(|(row, mass)| row.probability - mass)
                .sum();
            assert!((rejected_mass - greedy.rejected).abs() < 1e-12);
            assert!(
                (0.1 - 1e-12..=0.45 + 1e-12).contains(&greedy.rejected),
                "{per_second}: {greedy:?}"
            );
            for _ in 0..20_000 {
                let share = 0.1 + 0.35 * uniform();
                // Rows: rejected masses in their capacities summing to `share`.
                let mut left = share;
                let mut masses: Vec<f64> = cycle.rows.iter().map(|row| row.probability).collect();
                let mut order = [0usize, 1, 2];
                order.sort_by(|_, _| {
                    if uniform() < 0.5 {
                        std::cmp::Ordering::Less
                    } else {
                        std::cmp::Ordering::Greater
                    }
                });
                for (index, &row) in order.iter().enumerate() {
                    let take = if index == 2 {
                        left.min(masses[row])
                    } else {
                        (uniform() * masses[row]).min(left)
                    };
                    masses[row] -= take;
                    left -= take;
                }
                if left > 1e-12 {
                    continue;
                }
                // Receipts: any part of the clock of mass `share`, anywhere inside each atom.
                let clock = &cycle.rejection.clock;
                let mut used: Vec<f64> =
                    clock.iter().map(|&(_, _, mass)| uniform() * mass).collect();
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
                let seconds: f64 = used
                    .iter()
                    .zip(clock)
                    .map(|(part, &(lo, hi, _))| part * (lo + (hi - lo) * uniform()))
                    .sum();
                assert!(
                    total(&masses, placed, seconds) >= least - 1e-12,
                    "{per_second}: {masses:?} {placed} {seconds} below {least}"
                );
            }
        }
    }
}

#[cfg(test)]
mod calendar_collocation_tests {
    use super::{
        CAL_FILL, CAL_IMPROVE, CAL_KINDS, CAL_RECEDE, CAL_REST, CalendarGrid, CalendarPiece,
        CalendarTables, QueueContinuationRemoval, QueueEventRow, ServicePmf, StepTimeLaw,
        calendar_collocation,
    };

    fn row(
        probability: f64,
        elapsed: f64,
        change: f64,
        carried: f64,
        trade: Option<(i8, usize)>,
        touch_changed: bool,
        shift: Option<(i8, bool)>,
    ) -> QueueEventRow {
        QueueEventRow {
            probability,
            elapsed_seconds: elapsed,
            support_upper_seconds: f64::INFINITY,
            price_change_ticks: change,
            carried_ticks: carried,
            trade,
            touch_changed,
            shift,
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
                    row: index,
                    mass: row.probability * rate * (-rate * t).exp(),
                    seconds: t,
                    change_ticks: row.price_change_ticks,
                    carried_ticks: row.carried_ticks,
                });
            }
            Ok(())
        };
        run(&StepTimeLaw {
            source: None,
            scale: 1.0 / rate,
            horizon: f64::INFINITY,
            rate_bound: rate,
            change_bound: 2.0,
            survival: &survival,
            density: &density,
            atoms: Vec::new(),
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
            ServicePmf {
                zero: 0.0,
                bins: vec![(1, 1, 1.0)],
                tail: None,
            },
            ServicePmf {
                zero: 0.0,
                bins: vec![(1, 1, 1.0)],
                tail: None,
            },
        ];
        let impacts: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|_| 0.5)).collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.0, 0.0],
            ahead_odds: 1.0,
            level_lots: [8, 8],
            own_lots: 3,
            position_limits: [12, 12],
        };
        let (lambda, mu) = (serve * rate, (serve + improve + recede) * rate);
        let last = 30.0;
        let mut bounds = Vec::new();
        for order in [8_usize, 16, 32] {
            let mut work = usize::MAX / 4;
            let tables = poisson(&rows, rate, |time| {
                let grid = CalendarGrid::new(time.scale, vec![0.0, last], order, 0).unwrap();
                calendar_collocation(
                    1, false, &rows, time, &grid, &pmfs, &impacts, &impacts, &removal, 12, None,
                    &mut work,
                )
                .unwrap()
            });
            assert_eq!(tables.positions, 12);
            let (mut worst, mut bound) = (0.0_f64, 0.0_f64);
            for x in 1..=12_i64 {
                let (error, limit_error) = tables.error(x).unwrap();
                let whole = tables.limit(x).unwrap();
                let ratio = (lambda / mu).powi(x as i32);
                assert!(
                    (whole[CAL_FILL] - ratio).abs() <= limit_error[CAL_FILL] + 1e-13,
                    "limit x {x}: {} against {ratio}",
                    whole[CAL_FILL]
                );
                // The whole law as a lot: W, and F = E[time of the fill;
                // filled] = (x/μ)(λ/μ)ˣ.
                let (lot, lot_error) = tables.whole(x).unwrap();
                assert_eq!(lot.fill.to_bits(), whole[CAL_FILL].to_bits());
                let fill_seconds = x as f64 / mu * ratio;
                assert!(
                    (lot.fill_seconds - fill_seconds).abs() <= lot_error.fill_seconds + 1e-12,
                    "F x {x}: {} against {fill_seconds}, bound {:e}",
                    lot.fill_seconds,
                    lot_error.fill_seconds
                );
                // The whole law by first row sums to the whole law, every
                // row's part in its own place (four rows here).
                let mut by_rows = super::ContinuationLot::default();
                for index in 0..rows.len() {
                    by_rows.add(&tables.whole_by_row(index, x).unwrap(), 1.0);
                }
                for (name, ours, theirs) in [
                    ("W", by_rows.fill, lot.fill),
                    ("C", by_rows.mark, lot.mark),
                    ("F", by_rows.fill_seconds, lot.fill_seconds),
                    ("D", by_rows.rest_seconds, lot.rest_seconds),
                    ("R", by_rows.recede, lot.recede),
                    ("C_R", by_rows.recede_mark, lot.recede_mark),
                ] {
                    assert!(
                        (ours - theirs).abs() <= 1e-12 * theirs.abs().max(1.0),
                        "x {x} {name} by row: {ours} against {theirs}"
                    );
                }
                // The serving row alone fills the lot at the first event,
                // and only at x = 1: its part of W is its mass there.
                let serving = tables.whole_by_row(0, x).unwrap();
                assert!(
                    serving.fill >= if x == 1 { serve - 1e-12 } else { 0.0 }
                        && serving.fill <= serve + 1e-12,
                    "x {x}: {}",
                    serving.fill
                );
                let receding = tables.whole_by_row(3, x).unwrap();
                assert!(
                    (receding.recede - recede).abs() <= 1e-12 && receding.fill == 0.0,
                    "x {x}: {receding:?}"
                );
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
                    for (kind, truth) in [
                        (CAL_FILL, fill),
                        (CAL_IMPROVE, ended),
                        (CAL_RECEDE, ended * recede / improve),
                        (CAL_REST, rest),
                    ] {
                        let off = (value[kind] - truth).abs();
                        assert!(
                            off <= error[kind] + 1e-13,
                            "order {order} x {x} v {v} kind {kind}: off {off:e}, bound {:e}",
                            error[kind]
                        );
                        if kind != CAL_REST {
                            worst = worst.max(off);
                        }
                    }
                }
                bound = bound
                    .max(error[CAL_FILL])
                    .max(error[CAL_IMPROVE])
                    .max(error[CAL_RECEDE]);
            }
            eprintln!(
                "order {order}: true error {worst:.2e}, bound {bound:.2e}, {} without a bound",
                tables.unresolved
            );
            if order == 32 {
                // Every kind's remainder was taken from decaying coefficients
                // and covered the interpolant of four times the degree.
                assert_eq!(tables.unresolved, 0);
            }
            bounds.push((worst, bound));
        }
        // Spectral: each doubling of the order gains orders of magnitude.
        assert!(
            bounds[1].1 < bounds[0].1 / 10.0 && bounds[2].1 < bounds[1].1 / 10.0,
            "{bounds:?}"
        );
        assert!(bounds[2].1 < 1e-5, "{bounds:?}");
    }

    /// With removal, two serving measures, trades that move the touch and
    /// price marks, where no closed form is at hand: the tables of a lower
    /// order differ from those of twice the order by no more than the two
    /// bounds together, at every position, kind and time; the whole Keep law
    /// (the limit) bounds each end's probability at the last time; and the
    /// lot rests, fills or ends: the three ends and the resting share are
    /// one law.
    #[test]
    fn collocation_orders_agree_within_their_bounds_under_removal() {
        let rate = 5.0;
        let rows = [
            row(0.08, 1.0 / rate, -1.0, 0.0, None, true, Some((1, false))),
            row(0.07, 1.0 / rate, 1.0, 0.0, None, true, Some((-1, true))),
            row(0.06, 1.0 / rate, 0.5, 0.0, None, true, Some((1, true))),
            row(0.05, 1.0 / rate, -0.5, 0.0, None, true, Some((-1, false))),
            row(
                0.12,
                1.0 / rate,
                0.0,
                0.4,
                Some((-1, 0)),
                true,
                Some((1, false)),
            ),
            row(
                0.10,
                1.0 / rate,
                0.0,
                -0.3,
                Some((1, 1)),
                true,
                Some((-1, true)),
            ),
            row(0.20, 1.0 / rate, 0.0, 0.2, Some((-1, 1)), false, None),
            row(0.17, 1.0 / rate, 0.0, -0.1, Some((1, 0)), false, None),
            row(0.15, 1.0 / rate, 0.25, 0.25, None, false, None),
        ];
        let pmfs = vec![
            ServicePmf {
                zero: 0.2,
                bins: vec![(1, 2, 0.15), (3, 5, 0.1)],
                tail: Some((6, 0.1, 0.5)),
            },
            // Of mass one: 0.1 + 0.3 + 3·0.1 + 0.12/(1 − 0.6).
            ServicePmf {
                zero: 0.1,
                bins: vec![(1, 1, 0.3), (2, 4, 0.1)],
                tail: Some((5, 0.12, 0.6)),
            },
        ];
        let impacts: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { -1.5 }))
            .collect();
        let abs: Vec<ServicePmf> = pmfs
            .iter()
            .map(|pmf| pmf.weighted(|k| if k < 3 { 0.5 } else { 1.5 }))
            .collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.3, 0.4],
            ahead_odds: 1.5,
            level_lots: [8, 10],
            own_lots: 3,
            position_limits: [30, 30],
        };
        let last = 12.0;
        let solve = |order: usize| -> Vec<CalendarTables> {
            let mut work = usize::MAX / 4;
            poisson(&rows, rate, |time| {
                let grid = CalendarGrid::new(time.scale, vec![0.0, last], order, 0).unwrap();
                [-1_i8, 1].map(|side| {
                    calendar_collocation(
                        side, false, &rows, time, &grid, &pmfs, &impacts, &abs, &removal, 30, None,
                        &mut work,
                    )
                    .unwrap()
                })
            })
            .into()
        };
        let (coarse, fine) = (solve(12), solve(24));
        let mut bound = 0.0_f64;
        for (low, high) in coarse.iter().zip(&fine) {
            assert_eq!((low.positions, high.positions), (30, 30));
            for x in 1..=30_i64 {
                let ((low_error, _), (high_error, limit_error)) =
                    (low.error(x).unwrap(), high.error(x).unwrap());
                for step in 1..=200 {
                    let v = last * (f64::from(step) / 200.0).powi(3);
                    let (a, b) = (low.at(v, x).unwrap(), high.at(v, x).unwrap());
                    for kind in 0..CAL_KINDS {
                        assert!(
                            (a[kind] - b[kind]).abs() <= low_error[kind] + high_error[kind] + 1e-12,
                            "x {x} v {v} kind {kind}: {} against {}, bounds {:e} and {:e}",
                            a[kind],
                            b[kind],
                            low_error[kind],
                            high_error[kind]
                        );
                    }
                }
                let (end, whole) = (high.at(last, x).unwrap(), high.limit(x).unwrap());
                let mut resting = 1.0;
                for kind in [CAL_FILL, CAL_IMPROVE, CAL_RECEDE] {
                    assert!(
                        end[kind] <= whole[kind] + high_error[kind] + limit_error[kind] + 1e-12,
                        "x {x} kind {kind}: {} past its limit {}",
                        end[kind],
                        whole[kind]
                    );
                    resting -= whole[kind];
                    bound = bound.max(high_error[kind]);
                }
                // The whole law leaves no lot resting.
                assert!(
                    resting.abs()
                        <= 3.0
                            * limit_error[CAL_FILL]
                                .max(limit_error[CAL_IMPROVE])
                                .max(limit_error[CAL_RECEDE])
                            + 1e-10,
                    "x {x}: {resting:e} rests for good"
                );
            }
        }
        assert!(bound < 1e-3, "bound {bound:e}");
    }

    /// An atom of the time law: events at a constant rate until the review
    /// horizon H, and a step on which nothing happens by H with mass
    /// e^{−rate·H}, after which the next step starts afresh. The process is
    /// the same Poisson process, so the truncated law is the closed form of
    /// the law without an atom, while the tables are solved on segments
    /// that end at the multiples of H (where each table's slope may jump).
    #[test]
    fn collocation_carries_the_horizon_atom_across_its_segments() {
        let (rate, horizon) = (4.0, 0.6);
        let nothing = f64::exp(-rate * horizon);
        let (serve, leave, improve, recede) = (0.35, 0.40, 0.10, 0.15);
        let rows = [
            row(
                serve * (1.0 - nothing),
                1.0 / rate,
                0.0,
                0.0,
                Some((-1, 0)),
                false,
                None,
            ),
            row(
                leave * (1.0 - nothing),
                1.0 / rate,
                0.0,
                0.0,
                Some((1, 1)),
                false,
                None,
            ),
            row(
                improve * (1.0 - nothing),
                1.0 / rate,
                0.5,
                0.5,
                None,
                true,
                Some((1, true)),
            ),
            row(
                recede * (1.0 - nothing),
                1.0 / rate,
                -1.0,
                -1.0,
                None,
                true,
                Some((1, false)),
            ),
            row(nothing, horizon, 0.0, 0.0, None, false, None),
        ];
        let shares = [serve, leave, improve, recede];
        let pmfs = vec![
            ServicePmf {
                zero: 0.0,
                bins: vec![(1, 1, 1.0)],
                tail: None,
            },
            ServicePmf {
                zero: 0.0,
                bins: vec![(1, 1, 1.0)],
                tail: None,
            },
        ];
        let impacts: Vec<ServicePmf> = pmfs.iter().map(|pmf| pmf.weighted(|_| 0.5)).collect();
        let removal = QueueContinuationRemoval {
            per_lot_rates: [0.0, 0.0],
            ahead_odds: 1.0,
            level_lots: [8, 8],
            own_lots: 3,
            position_limits: [8, 8],
        };
        let survival = |t: f64| (-rate * t).exp();
        let density = |t: f64, out: &mut Vec<CalendarPiece>| -> crate::Result<()> {
            for (index, share) in shares.iter().enumerate() {
                out.push(CalendarPiece {
                    row: index,
                    mass: share * rate * (-rate * t).exp(),
                    seconds: t,
                    change_ticks: rows[index].price_change_ticks,
                    carried_ticks: rows[index].carried_ticks,
                });
            }
            Ok(())
        };
        let time = StepTimeLaw {
            source: None,
            scale: 1.0 / rate,
            horizon,
            rate_bound: rate,
            change_bound: 2.0,
            survival: &survival,
            density: &density,
            atoms: vec![CalendarPiece {
                row: 4,
                mass: nothing,
                seconds: horizon,
                change_ticks: 0.0,
                carried_ticks: 0.0,
            }],
        };
        // Segments at H … 5H (the atom's weight to the fifth is below
        // 1e-5), then to 10 H; six positions, whose fills come within it.
        let last = 6.0;
        let breaks: Vec<f64> = (0..=5)
            .map(|k| f64::from(k) * horizon)
            .chain(std::iter::once(last))
            .collect();
        let grid = CalendarGrid::new(time.scale, breaks, 32, 0).unwrap();
        let mut work = usize::MAX / 4;
        let tables = calendar_collocation(
            1, false, &rows, &time, &grid, &pmfs, &impacts, &impacts, &removal, 6, None, &mut work,
        )
        .unwrap();
        assert_eq!((tables.positions, tables.seconds().len()), (6, 192));
        let (lambda, mu) = (serve * rate, (serve + improve + recede) * rate);
        let (mut bound, mut worst) = (0.0_f64, 0.0_f64);
        let mut report = String::new();
        for x in 1..=6_i64 {
            let (error, limit_error) = tables.error(x).unwrap();
            let ratio = (lambda / mu).powi(x as i32);
            assert!(
                (tables.limit(x).unwrap()[CAL_FILL] - ratio).abs() <= limit_error[CAL_FILL] + 1e-12,
                "limit x {x}"
            );
            let mut off_here = 0.0_f64;
            for step in 1..=600 {
                let v = last * f64::from(step) / 600.0;
                let value = tables.at(v, x).unwrap();
                let fill = ratio * gamma_cdf(x as usize, mu * v);
                let mut rest = 0.0;
                for k in 0..x as usize {
                    rest += (lambda / mu).powi(k as i32) * gamma_cdf(k + 1, mu * v) / mu;
                }
                for (kind, truth) in [(CAL_FILL, fill), (CAL_REST, rest)] {
                    let off = (value[kind] - truth).abs();
                    assert!(
                        off <= error[kind] + 1e-12,
                        "x {x} v {v} kind {kind}: off {off:e}, bound {:e}",
                        error[kind]
                    );
                    off_here = off_here.max(off);
                }
            }
            report.push_str(&format!(
                " x {x}: off {off_here:.2e}, bounds {:.2e} {:.2e};",
                error[CAL_FILL], error[CAL_REST]
            ));
            worst = worst.max(off_here);
            bound = bound.max(error[CAL_FILL]);
        }
        let parts = format!(
            "unresolved {}, defect {:e}, quadrature {:e}, left out {:e};{report}",
            tables.unresolved, tables.defect, tables.quadrature, tables.left_out
        );
        // The tables themselves are right across the segments, every one
        // has a bound, and the bound is of the size it has without an atom.
        assert!(worst < 1e-7, "true error {worst:e}; {parts}");
        assert_eq!(tables.unresolved, 0, "{parts}");
        assert!(bound < 1e-5, "bound {bound:e}; {parts}");
    }
}
