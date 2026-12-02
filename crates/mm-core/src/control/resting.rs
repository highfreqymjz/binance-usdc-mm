//! Event-by-event value of resting orders through the review (final design
//! §6, §8.1): the structural residual of the orders that still rest after a
//! kernel step, relative to the solved inventory continuation H.
//!
//! The state is the inventory, at most one resting order on each side with
//! its generation, remaining quantity, queue-ahead enclosure and the age of a
//! cancel in flight, the external touch, the elapsed time and an enclosure of
//! the Hawkes memory. Each state is propagated through the same first-arrival
//! review rows the decision uses: an aggregate trade on either aggressor
//! side, a touch shift or the review deadline. One aggregate trade has one
//! aggressor and one price, so a single event fills at most the order it
//! reaches on that side, through the same-price FIFO tails τ_k = P(S ≥ A + k).
//! Across events both sides can fill in any order; their joint inventory
//! path, and with it the bid × ask cross term of the inventory moments,
//! enters through the successor inventory at which H is evaluated after every
//! event. Nothing assumes that the two sides are exclusive over the review or
//! independent.
//!
//! The valued policy keeps the orders until the review deadline and then
//! cancels them, one request each (the cancel option). The Trader re-decides
//! at the review and may do better, so in score this lower-bounds the
//! re-deciding policy. A cancel in flight, sent at the deadline or by the
//! command under review, is effective at the venue by age t with probability
//! F(t); until then the order keeps being served by the same rows. A command
//! takes effect before its receipt returns, so the measured confirmation
//! (receipt) law bounds F only from below: F(t) ∈ [F_receipt(t), 1]. A branch
//! on which the order still rests at age a removes it by age b with the
//! conditional mass [F(b) − F(a)] / [1 − F(a)], and joint outcomes of several
//! cancels and the row's fill carry Fréchet bounds, not products of
//! marginals. Where F(a) can be 1 that conditional mass is only [0, 1]: no
//! row can tighten it, and the branch is valued by the enclosure of every
//! fill its orders can still receive before the operating end.
//!
//! A branch whose reach mass times its largest fill value is at most one
//! ledger cash atom stops expanding; it is then valued by the enclosure of
//! every remaining fill of its orders (and the cancel requests still owed).
//!
//! Modeling statements, not enclosures:
//! - covariates stay at their cut values within the review, as in the kernel;
//! - a touch that improves moves one tick: a new better level is not
//!   observable in advance. A receding touch moves to the next level the
//!   book displayed at the cut, with that level's displayed size;
//! - without the inventory continuation (while it is itself being solved)
//!   the orders are cancelled at the next cut without valuing in-flight fills.
use super::interval::Interval;
use super::inventory::{InventoryQuery, InventoryValues, SolverWork, reserve_solver_items};
use super::kernel::{ARRIVAL_BOUNDARIES_NS, EventTag, InventoryReviewKernel, KernelInput, KernelOrder, StepRow};
use super::market::Touch;
use super::model::CommandOperation;
use super::reward::{CAPITAL_SECONDS, REQUESTS, ValueVector};
use crate::Result;
use crate::joint::control::OrderKey;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashMap;

/// Work of the resting propagation since the last `take_propagation_stats`
/// on this thread: one decision evaluation's cost for offline replay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestingPropagationStats {
    pub solves: u64,
    pub states: u64,
    pub kernels: u64,
    pub elapsed_ns: u64,
    /// Roots, wall time while expanding, and states given stopped values.
    #[serde(default)]
    pub roots: u64,
    #[serde(default)]
    pub expansion_ns: u64,
    #[serde(default)]
    pub stopped: u64,
}

thread_local! {
    static STATS: RefCell<RestingPropagationStats> = RefCell::new(RestingPropagationStats::default());
    /// Measured wall cost on this thread of one stopped value and of one
    /// node in the backward pass, in nanoseconds (zero: not yet measured).
    static UNIT_COSTS: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) };
    /// Measured mean wall cost (ns) and new states of one expansion.
    static EXPANSION_COST: std::cell::Cell<(f64, f64)> = const { std::cell::Cell::new((0.0, 0.0)) };
}

/// Return and reset this thread's propagation counters.
pub fn take_propagation_stats() -> RestingPropagationStats {
    STATS.with(|stats| std::mem::take(&mut *stats.borrow_mut()))
}

fn record(update: impl FnOnce(&mut RestingPropagationStats)) {
    STATS.with(|stats| update(&mut stats.borrow_mut()));
}

/// The external displayed book at the decision cut, own quantity removed,
/// in ticks and lots: bids by descending price, asks by ascending price.
#[derive(Debug, Clone, Default)]
pub struct DisplayedLevels {
    bids: Vec<(i64, i64)>,
    asks: Vec<(i64, i64)>,
    bid_floor_ticks: i64,
    ask_ceiling_ticks: i64,
}

impl DisplayedLevels {
    pub fn from_book(
        book: &crate::facts::Book, tick_atoms: i64, lot_atoms: i64, own: &[KernelOrder],
    ) -> Option<Self> {
        let coverage = book.coverage.as_ref().filter(|_| book.invalid.is_none())?;
        if tick_atoms <= 0 || lot_atoms <= 0 {
            return None;
        }
        let levels = |side: i8, entries: Vec<(i64, i64)>| -> Vec<(i64, i64)> {
            entries.into_iter().filter(|(price, _)| price % tick_atoms == 0).filter_map(|(price, quantity)| {
                let ticks = price / tick_atoms;
                let own_lots: i64 = own.iter().filter(|order| order.side == side && order.price_ticks == ticks)
                    .map(|order| order.remaining_lots).sum();
                let lots = quantity / lot_atoms - own_lots;
                (lots > 0).then_some((ticks, lots))
            }).collect()
        };
        Some(Self {
            bids: levels(1, book.bids.iter().rev().map(|(price, quantity)| (*price, *quantity)).collect()),
            asks: levels(-1, book.asks.iter().map(|(price, quantity)| (*price, *quantity)).collect()),
            bid_floor_ticks: coverage.bid_floor.div_euclid(tick_atoms)
                + i64::from(coverage.bid_floor.rem_euclid(tick_atoms) != 0),
            ask_ceiling_ticks: coverage.ask_ceiling.div_euclid(tick_atoms),
        })
    }

    /// The next displayed level strictly behind a touch price, or the
    /// covered book edge when none is displayed.
    fn behind(&self, side: i8, touch: i64) -> (i64, i64) {
        if side > 0 {
            self.bids.iter().copied().find(|(price, _)| *price < touch)
                .unwrap_or((self.bid_floor_ticks.min(touch - 1), 0))
        } else {
            self.asks.iter().copied().find(|(price, _)| *price > touch)
                .unwrap_or((self.ask_ceiling_ticks.max(touch + 1), 0))
        }
    }

    fn size_at(&self, side: i8, price: i64) -> Option<i64> {
        let levels = if side > 0 { &self.bids } else { &self.asks };
        levels.iter().find(|(level, _)| *level == price).map(|(_, lots)| *lots)
    }
}

/// A cancel in flight for a resting order. `age` is its age at the state;
/// `live_at` is the age at which the branch last conditioned the order on
/// still resting (the cancel not yet effective). The next removal mass is
/// conditional on that event: P(T <= age | T > live_at).
#[derive(Debug, Clone, PartialEq)]
struct InFlightCancel {
    key: OrderKey,
    age: Interval,
    live_at: Interval,
}

/// One resting configuration at an uncertain time after the decision cut.
#[derive(Debug, Clone)]
pub(super) struct RestingState {
    pub inventory_lots: i64,
    pub orders: Vec<KernelOrder>,
    /// The cancel in flight for each such order, sorted by key.
    cancels: Vec<InFlightCancel>,
    /// The review deadline has passed and every order's cancel was sent.
    after_deadline: bool,
    pub touch: Touch,
    /// Seconds since the decision cut.
    pub elapsed_seconds: Interval,
    /// Lower enclosure of the memory at the state's actual time.
    memory_h: Vec<Vec<f64>>,
    /// Width added to every channel's memory in each decay.
    memory_error_by_decay: Vec<f64>,
}

type StateKey = (
    i64, Vec<(i8, i64, i64, u64, u64)>, Vec<(u64, u64, u64, u64, u64, u64)>, bool,
    (i64, i64, [i64; 2], [i64; 2]), (u64, u64),
);

impl RestingState {
    fn key(&self) -> StateKey {
        let mut orders: Vec<_> = self.orders.iter()
            .map(|order| (order.side, order.price_ticks, order.remaining_lots, order.key.id, order.key.generation))
            .collect();
        orders.sort_unstable();
        (
            self.inventory_lots, orders,
            self.cancels.iter().map(|cancel| (
                cancel.key.id, cancel.key.generation, cancel.age.lower.to_bits(), cancel.age.upper.to_bits(),
                cancel.live_at.lower.to_bits(), cancel.live_at.upper.to_bits(),
            )).collect(),
            self.after_deadline,
            (self.touch.bid_ticks, self.touch.ask_ticks, self.touch.next_gap_ticks, self.touch.depth_lots),
            (self.elapsed_seconds.lower.to_bits(), self.elapsed_seconds.upper.to_bits()),
        )
    }

    fn cancel(&self, key: &OrderKey) -> Option<&InFlightCancel> {
        self.cancels.iter().find(|cancel| &cancel.key == key)
    }

    fn cancel_age(&self, key: &OrderKey) -> Option<Interval> {
        self.cancel(key).map(|cancel| cancel.age)
    }

    /// Enclose both states in one: the same key, hulls of queue and memory.
    fn absorb(&mut self, other: &Self) -> Result<()> {
        for order in &mut self.orders {
            let peer = other.orders.iter().find(|peer| peer.key == order.key)
                .ok_or("merged resting states differ in their orders")?;
            order.ahead_lots = order.ahead_lots.hull(peer.ahead_lots);
        }
        for (k, error) in self.memory_error_by_decay.iter_mut().enumerate() {
            let mut widest = 0.0_f64;
            for (mine, theirs) in self.memory_h.iter().zip(&other.memory_h) {
                let low = mine[k].min(theirs[k]);
                let high = (mine[k] + *error).max(theirs[k] + other.memory_error_by_decay[k]);
                widest = widest.max((high - low).next_up());
            }
            *error = widest;
        }
        for (mine, theirs) in self.memory_h.iter_mut().zip(&other.memory_h) {
            for (value, other) in mine.iter_mut().zip(theirs) {
                *value = value.min(*other);
            }
        }
        Ok(())
    }
}

struct Outcome {
    probability: Interval,
    reward: ValueVector,
    successor: Option<usize>,
}

struct Branch {
    probability: Interval,
    outcomes: Vec<Outcome>,
}

enum Expansion {
    Terminal(ValueVector),
    Branches(Vec<(Interval, Vec<(Interval, ValueVector, Option<RestingState>)>)>),
}

struct Node {
    state: RestingState,
    reach: f64,
    terminal: Option<ValueVector>,
    branches: Vec<Branch>,
}

/// Values resting states from one decision cut.
pub(super) struct RestingValuation<'a, 'm> {
    cut: &'a KernelInput<'m>,
    values: Option<&'a InventoryValues>,
    contract: &'a crate::contracts::Contract,
    levels: Option<&'a DisplayedLevels>,
    /// Seconds from the cut to the operating end.
    operating_seconds: f64,
    fee_quantum: f64,
    /// One ledger cash atom.
    tolerance: f64,
    grid: Vec<f64>,
    /// Cancel confirmation-time points: the age grid and the post-deadline step.
    cancel_grid: Vec<f64>,
    cache: HashMap<(StateKey, Vec<u64>), ValueVector>,
    /// Expansion in every propagation of this valuation ends here: half of
    /// the time left at its first propagation. Each propagation expands only
    /// while its own stopped values and backward pass would still finish by
    /// then; after it the remaining propagations take stopped values only.
    expansion_until: Option<Option<std::time::Instant>>,
}

impl<'a, 'm> RestingValuation<'a, 'm> {
    /// `values` is the solved inventory continuation. Without it (while that
    /// continuation is itself being solved) every resting order is cancelled
    /// at the next cut.
    pub(super) fn new(
        cut: &'a KernelInput<'m>, values: Option<&'a InventoryValues>, contract: &'a crate::contracts::Contract,
        levels: Option<&'a DisplayedLevels>, operating_end_ns: u64, fee_rounding_scale: u8, tolerance: f64,
    ) -> Result<Self> {
        if fee_rounding_scale > 18 || !tolerance.is_finite() || tolerance <= 0.0 {
            return Err("invalid resting valuation settings".into());
        }
        let operating_seconds = operating_end_ns.checked_sub(cut.now_ns)
            .ok_or("Unknown: resting valuation is past the operating end")? as f64 / 1e9;
        let horizon = cut.horizon_seconds;
        let mut grid: Vec<f64> = std::iter::once(0.0)
            .chain(ARRIVAL_BOUNDARIES_NS.iter().map(|ns| *ns as f64 / 1e9).filter(|seconds| *seconds < horizon))
            .chain(std::iter::once(horizon))
            .collect();
        grid.dedup();
        let mut cancel_grid = vec![0.0];
        if let Some(law) = cut.execution.confirmation_latency.as_ref() {
            cancel_grid.extend(law.operations[1].iter().map(|point| point.seconds).filter(|seconds| *seconds > 0.0));
        }
        Ok(Self {
            cut, values, contract, levels, operating_seconds,
            fee_quantum: 10_f64.powi(-i32::from(fee_rounding_scale)).next_up(),
            tolerance, grid, cancel_grid, cache: HashMap::new(), expansion_until: None,
        })
    }

    /// The successor of a cut-level review row, before applying its fills:
    /// its time, touch and Hawkes memory. Orders and inventory are the
    /// caller's successor under that row's outcome; `cancelled` orders have a
    /// cancel in flight since the cut.
    pub(super) fn successor(
        &self, row: &StepRow, inventory_lots: i64, orders: Vec<KernelOrder>, cancelled: &[OrderKey],
    ) -> Result<RestingState> {
        let origin = RestingState {
            inventory_lots: self.cut.inventory_lots,
            orders: Vec::new(),
            cancels: Vec::new(),
            after_deadline: false,
            touch: self.cut.touch.clone(),
            elapsed_seconds: Interval::point(0.0),
            memory_h: self.cut.memory_h.to_vec(),
            memory_error_by_decay: self.cut.memory_error_by_decay.to_vec(),
        };
        let mut next = self.advance(&origin, row)?;
        next.inventory_lots = inventory_lots;
        let age = self.round_age(row.time_support_seconds)?;
        // Sent at the cut, where the order was known to rest: the first
        // removal mass of this cancel is conditional on age zero only.
        next.cancels = orders.iter().filter(|order| cancelled.contains(&order.key))
            .map(|order| InFlightCancel { key: order.key.clone(), age, live_at: Interval::point(0.0) }).collect();
        next.cancels.sort_by(|a, b| a.key.cmp(&b.key));
        next.orders = orders;
        self.reprice_queue(&mut next);
        Ok(next)
    }

    /// Successor time, touch, memory and cancel ages after one row.
    fn advance(&self, state: &RestingState, row: &StepRow) -> Result<RestingState> {
        let time = row.time_support_seconds;
        let elapsed = state.elapsed_seconds.add(time)?;
        let elapsed = Interval::new(self.round_down(elapsed.lower), self.round_up(elapsed.upper))?;
        let parameters = &self.cut.law.parameters;
        let mut memory_h = state.memory_h.clone();
        let mut errors = state.memory_error_by_decay.clone();
        for (k, beta) in parameters.beta.iter().enumerate() {
            // e^{-βb} ≤ decay ≤ e^{-βa}, rounded outward.
            let fastest = (-(beta * time.upper)).exp().next_down().max(0.0);
            let slowest = (-(beta * time.lower)).exp().next_up().min(1.0);
            let mut spread = 0.0_f64;
            for row_memory in &mut memory_h {
                let value = row_memory[k];
                spread = spread.max((value * (slowest - fastest)).next_up());
                row_memory[k] = (value * fastest).next_down().max(0.0);
            }
            errors[k] = ((errors[k] * slowest).next_up() + spread).next_up();
        }
        if let (EventTag::AggregateTrade { .. }, Some(channel)) = (row.event, row.aggregate_channel) {
            // h_jk += β_k g(q), g(q) = q / (q + scale) ∈ [g(1), 1).
            let law = parameters.channels.get(channel).ok_or("resting event channel outside the market law")?;
            let smallest = law.excitation_strength(1)?;
            for (k, beta) in parameters.beta.iter().enumerate() {
                memory_h[channel][k] = (memory_h[channel][k] + (beta * smallest).next_down()).next_down().max(0.0);
                errors[k] = (errors[k] + (beta * (1.0 - smallest)).next_up()).next_up();
            }
        }
        let mut touch = state.touch.clone();
        touch.bid_ticks = row.bid_after_ticks;
        touch.ask_ticks = row.ask_after_ticks;
        for (index, side) in [(0usize, 1i8), (1, -1)] {
            let (moved, improved, at) = if side > 0 {
                (touch.bid_ticks != state.touch.bid_ticks, touch.bid_ticks > state.touch.bid_ticks, touch.bid_ticks)
            } else {
                (touch.ask_ticks != state.touch.ask_ticks, touch.ask_ticks < state.touch.ask_ticks, touch.ask_ticks)
            };
            if !moved {
                continue;
            }
            match self.levels {
                Some(levels) => {
                    let (next, _) = levels.behind(side, at);
                    touch.next_gap_ticks[index] = (at - next).abs().max(1);
                    touch.depth_lots[index] = levels.size_at(side, at).unwrap_or(0);
                }
                None if improved => touch.next_gap_ticks[index] = 1,
                None => {}
            }
        }
        let mut cancels = state.cancels.clone();
        for cancel in &mut cancels {
            cancel.age = self.round_age(cancel.age.add(time)?)?;
        }
        Ok(RestingState {
            inventory_lots: state.inventory_lots,
            orders: state.orders.clone(),
            cancels,
            after_deadline: state.after_deadline,
            touch,
            elapsed_seconds: elapsed,
            memory_h,
            memory_error_by_decay: errors,
        })
    }

    fn round_down(&self, seconds: f64) -> f64 {
        self.grid.iter().copied().rev().find(|point| *point <= seconds).unwrap_or(0.0)
    }

    fn round_up(&self, seconds: f64) -> f64 {
        self.grid.iter().copied().find(|point| *point >= seconds).unwrap_or(seconds)
    }

    fn round_age(&self, age: Interval) -> Result<Interval> {
        let lower = self.cancel_grid.iter().copied().rev().find(|point| *point <= age.lower).unwrap_or(0.0);
        let upper = self.cancel_grid.iter().copied().find(|point| *point >= age.upper).unwrap_or(age.upper);
        Interval::new(lower, upper)
    }

    /// Enclosure of F(t) = P(the cancel is effective at the venue within `t`
    /// of its decision cut) at an uncertain age `t`. The cancel takes effect
    /// before its receipt returns, so the measured confirmation (receipt)
    /// law bounds F from below at the earliest age, rounded down; nothing
    /// measured bounds the effect time from above, so the upper end is 1.
    fn cancel_cdf(&self, age: Interval) -> Interval {
        let lower = self.cut.execution.confirmation_latency.as_ref()
            .map_or(0.0, |law| law.confirmed_by(CommandOperation::Cancel, age.lower).lower.next_down().max(0.0));
        Interval { lower, upper: 1.0 }
    }

    /// Enclosure of P(T ≤ b | T > a) = [F(b) − F(a)] / [1 − F(a)] =
    /// 1 − S(b)/S(a) for a cancel known not yet effective at age `a` and the
    /// later age `b`, with S = 1 − F. The survival ratio's upper end divides
    /// the largest S(b) by the smallest S(a) and its lower end the smallest
    /// by the largest, each rounded outward. When S(a) can vanish (F(a) = 1)
    /// the conditional law carries no mass and the enclosure is [0, 1]; when
    /// no time has passed it is zero.
    fn conditional_cancel(&self, live_at: Interval, age: Interval) -> Interval {
        if age.upper <= live_at.lower {
            return Interval::point(0.0);
        }
        let at = self.cancel_cdf(live_at);
        let by = self.cancel_cdf(age);
        let survival_at = Interval { lower: (1.0 - at.upper).next_down().max(0.0), upper: (1.0 - at.lower).next_up().min(1.0) };
        let survival_by = Interval { lower: (1.0 - by.upper).next_down().max(0.0), upper: (1.0 - by.lower).next_up().min(1.0) };
        if survival_at.upper <= 0.0 {
            return Interval { lower: 0.0, upper: 1.0 };
        }
        let ratio_upper = if survival_at.lower > 0.0 {
            (survival_by.upper / survival_at.lower).next_up().min(1.0)
        } else {
            1.0
        };
        let ratio_lower = (survival_by.lower / survival_at.upper).next_down().clamp(0.0, 1.0);
        Interval {
            lower: (1.0 - ratio_upper).next_down().clamp(0.0, 1.0),
            upper: (1.0 - ratio_lower).next_up().clamp(0.0, 1.0),
        }
    }

    /// Whether some cancel in flight has no informative conditional law: F
    /// at its conditioning age can be 1, so its removal mass over any later
    /// row is only [0, 1]. Expansion stops there.
    fn cancel_uninformative(&self, state: &RestingState) -> bool {
        state.cancels.iter().any(|cancel| self.cancel_cdf(cancel.live_at).upper >= 1.0)
    }

    /// An order strictly better than the external touch on its side has no
    /// external queue ahead; one at the touch has at most the size the cut's
    /// book displays there. Otherwise the queue ahead can only shrink.
    fn reprice_queue(&self, state: &mut RestingState) {
        for order in &mut state.orders {
            let touch = if order.side > 0 { state.touch.bid_ticks } else { state.touch.ask_ticks };
            let inside = if order.side > 0 { order.price_ticks > touch } else { order.price_ticks < touch };
            let mut upper = if inside { 0.0 } else { order.ahead_lots.upper };
            if order.price_ticks == touch
                && let Some(size) = self.levels.and_then(|levels| levels.size_at(order.side, touch))
            {
                upper = upper.min(Interval::from_integer(i128::from(size)).upper);
            }
            order.ahead_lots = Interval { lower: 0.0, upper };
        }
    }

    /// Cash value of the largest fill this state can still produce, per unit
    /// of reach mass: the scale below which a branch cannot move the value.
    fn value_scale(&self, state: &RestingState) -> Result<f64> {
        let support = self.cut.mark_support_ticks;
        let mut scale = 0.0;
        for order in &state.orders {
            let price = Interval::from_integer(i128::from(order.price_ticks));
            let edge = support.sub(price)?;
            let per_lot = edge.lower.abs().max(edge.upper.abs())
                + price.scale(self.cut.maker_fee_rate.abs())?.upper;
            scale += Interval::from_integer(i128::from(order.remaining_lots))
                .scale(per_lot)?.scale(self.cut.money_per_lot_tick)?.upper;
        }
        Ok(scale)
    }

    /// Value where expansion stops: the cancel requests still owed, and every
    /// joint fill the orders can still receive while those cancels are in
    /// flight, with H at the filled inventory. No measured law bounds when a
    /// cancel takes effect, so a fill can come at any time before the
    /// operating end.
    fn stopped_value(&self, state: &RestingState, work: &mut dyn SolverWork) -> Result<ValueVector> {
        let mut value = ValueVector::zero();
        let owed = state.orders.iter().filter(|order| state.cancel_age(&order.key).is_none()).count();
        value.resources[REQUESTS] = Interval::from_integer(owed as i128);
        let Some(values) = self.values else { return Ok(value) };
        let mut query = InventoryQuery::new(values);
        let remaining = Interval::new(0.0, (self.operating_seconds - state.elapsed_seconds.lower).max(0.0))?;
        let before = query.evaluate_with_work((state.inventory_lots, state.inventory_lots), remaining, work)?;
        // A stopped fill can come at any time before the operating end.
        let marked = Interval::new(0.0, self.operating_seconds.max(state.elapsed_seconds.upper))?;
        let mut combinations: Vec<(i64, ValueVector)> = vec![(0, ValueVector::zero())];
        for order in &state.orders {
            let mut next = Vec::new();
            for (signed, reward) in &combinations {
                for lots in 0..=order.remaining_lots {
                    work.charge(1)?;
                    next.push((signed + i64::from(order.side) * lots, reward.add(&self.fill_reward(order, lots, marked)?)?));
                }
            }
            combinations = next;
        }
        let mut hull: Option<ValueVector> = None;
        for (signed, reward) in combinations {
            let inventory = state.inventory_lots.checked_add(signed).ok_or("resting inventory overflow")?;
            let after = if signed == 0 { before.clone() }
                else { query.evaluate_with_work((inventory, inventory), remaining, work)? };
            let total = reward.add(&after.sub(&before)?)?;
            hull = Some(match hull { Some(prior) => prior.hull(&total)?, None => total });
        }
        value.add(&hull.ok_or("stopped resting state has no fill outcome")?)
    }

    /// Residual value of each state relative to H at its own inventory.
    pub(super) fn residuals(
        &mut self, roots: &[RestingState], work: &mut dyn SolverWork,
    ) -> Result<Vec<ValueVector>> {
        let mut answers = vec![None; roots.len()];
        let mut pending = Vec::new();
        for (index, root) in roots.iter().enumerate() {
            let key = Self::cache_key(root);
            match self.cache.get(&key) {
                Some(value) => answers[index] = Some(value.clone()),
                None => pending.push((index, key)),
            }
        }
        if !pending.is_empty() {
            let started = std::time::Instant::now();
            let states: Vec<_> = pending.iter().map(|(index, _)| roots[*index].clone()).collect();
            let solved = self.solve(&states, work);
            let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
            record(|stats| {
                stats.solves = stats.solves.saturating_add(1);
                stats.elapsed_ns = stats.elapsed_ns.saturating_add(elapsed);
            });
            for ((index, key), value) in pending.into_iter().zip(solved?) {
                self.cache.insert(key, value.clone());
                answers[index] = Some(value);
            }
        }
        answers.into_iter().map(|value| value.ok_or_else(|| "resting residual was not valued".into())).collect()
    }

    fn cache_key(state: &RestingState) -> (StateKey, Vec<u64>) {
        let mut bits: Vec<u64> = state.orders.iter()
            .flat_map(|order| [order.ahead_lots.lower.to_bits(), order.ahead_lots.upper.to_bits()])
            .collect();
        bits.extend(state.memory_h.iter().flatten().map(|value| value.to_bits()));
        bits.extend(state.memory_error_by_decay.iter().map(|value| value.to_bits()));
        (state.key(), bits)
    }

    fn solve(&mut self, roots: &[RestingState], work: &mut dyn SolverWork) -> Result<Vec<ValueVector>> {
        let mut nodes: Vec<Node> = Vec::new();
        let mut layer: HashMap<StateKey, usize> = HashMap::new();
        let mut root_nodes = Vec::with_capacity(roots.len());
        reserve_solver_items::<Node>(work, roots.len())?;
        for root in roots {
            let key = root.key();
            let index = match layer.get(&key) {
                Some(&index) => {
                    nodes[index].state.absorb(root)?;
                    index
                }
                None => {
                    nodes.push(Node { state: root.clone(), reach: 1.0, terminal: None, branches: Vec::new() });
                    layer.insert(key, nodes.len() - 1);
                    nodes.len() - 1
                }
            };
            root_nodes.push(index);
        }
        let mut current: Vec<usize> = layer.values().copied().collect();
        current.sort_unstable();
        record(|stats| stats.roots = stats.roots.saturating_add(roots.len() as u64));
        // Anytime expansion: every unexpanded state takes its stopped value,
        // a rigorous enclosure, so less time only widens the result.
        let solve_started = std::time::Instant::now();
        let deadline = *self.expansion_until
            .get_or_insert_with(|| work.time_left().map(|left| solve_started + left / 2));
        // Expansion stops when the work it leaves (a stopped value for each
        // state not expanded, then the backward pass over every node), at
        // the unit costs measured on this host, would not finish in time.
        let (mut stop_ns, back_ns) = UNIT_COSTS.with(std::cell::Cell::get);
        let (mut expand_ns, mut expand_children) = EXPANSION_COST.with(std::cell::Cell::get);
        let mut expansions = (std::time::Duration::ZERO, 0usize, 0u32);
        let mut stop_phase = (std::time::Duration::ZERO, 0u32);
        let mut expanding = true;
        while !current.is_empty() {
            let mut next: HashMap<StateKey, usize> = HashMap::new();
            for (position, &index) in current.iter().enumerate() {
                work.charge(1)?;
                record(|stats| stats.states = stats.states.saturating_add(1));
                if expanding {
                    let now = std::time::Instant::now();
                    // After one more expansion: its own cost and its new states.
                    let owed = (current.len() - position + next.len()) as f64 + expand_children;
                    let finish = now + std::time::Duration::from_nanos(
                        (expand_ns + stop_ns * owed + back_ns * (nodes.len() as f64 + expand_children)).min(1e18) as u64,
                    );
                    expanding = !deadline.is_some_and(|deadline| finish >= deadline);
                    if !expanding {
                        let spent = u64::try_from(solve_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                        record(|stats| stats.expansion_ns = stats.expansion_ns.saturating_add(spent));
                    }
                }
                if !expanding {
                    record(|stats| stats.stopped = stats.stopped.saturating_add(1));
                    let value = if nodes[index].state.orders.is_empty() {
                        ValueVector::zero()
                    } else {
                        let measured = std::time::Instant::now();
                        let value = self.stopped_value(&nodes[index].state, work)?;
                        stop_phase = (stop_phase.0 + measured.elapsed(), stop_phase.1 + 1);
                        value
                    };
                    nodes[index].terminal = Some(value);
                    continue;
                }
                let state = nodes[index].state.clone();
                let reach = nodes[index].reach;
                if stop_ns == 0.0 && !state.orders.is_empty() {
                    // Measure one stopped value before the frontier grows.
                    let measured = std::time::Instant::now();
                    self.stopped_value(&state, work)?;
                    stop_ns = measured.elapsed().as_nanos() as f64;
                }
                let expand_started = (std::time::Instant::now(), nodes.len());
                let expanded = match self.expand(&state, reach, work)? {
                    Expansion::Terminal(value) => {
                        nodes[index].terminal = Some(value);
                        continue;
                    }
                    Expansion::Branches(expanded) => expanded,
                };
                let mut branches = Vec::with_capacity(expanded.len());
                for (probability, outcomes) in expanded {
                    let mut resolved = Vec::with_capacity(outcomes.len());
                    for (conditional, reward, successor) in outcomes {
                        let successor = match successor {
                            None => None,
                            Some(successor) => {
                                let mass = (reach * probability.upper * conditional.upper).min(1.0);
                                let key = successor.key();
                                let target = match next.get(&key) {
                                    Some(&target) => {
                                        nodes[target].state.absorb(&successor)?;
                                        nodes[target].reach = (nodes[target].reach + mass).min(1.0);
                                        target
                                    }
                                    None => {
                                        reserve_solver_items::<Node>(work, 1)?;
                                        nodes.push(Node { state: successor, reach: mass, terminal: None, branches: Vec::new() });
                                        next.insert(key, nodes.len() - 1);
                                        nodes.len() - 1
                                    }
                                };
                                Some(target)
                            }
                        };
                        resolved.push(Outcome { probability: conditional, reward, successor });
                    }
                    branches.push(Branch { probability, outcomes: resolved });
                }
                nodes[index].branches = branches;
                expansions = (expansions.0 + expand_started.0.elapsed(),
                    expansions.1 + (nodes.len() - expand_started.1), expansions.2 + 1);
                expand_ns = expansions.0.as_nanos() as f64 / f64::from(expansions.2);
                expand_children = expansions.1 as f64 / f64::from(expansions.2);
            }
            current = next.values().copied().collect();
            current.sort_unstable();
        }
        if stop_phase.1 > 0 {
            stop_ns = stop_phase.0.as_nanos() as f64 / f64::from(stop_phase.1);
        }
        let backward_started = std::time::Instant::now();
        // Successors are always created after their predecessors.
        let mut values: Vec<Option<ValueVector>> = vec![None; nodes.len()];
        for index in (0..nodes.len()).rev() {
            work.charge(1)?;
            let node = &nodes[index];
            let value = match &node.terminal {
                Some(value) => value.clone(),
                None if node.branches.is_empty() => ValueVector::zero(),
                None => {
                    let mut mixed = Vec::with_capacity(node.branches.len());
                    for branch in &node.branches {
                        let mut outcomes = Vec::with_capacity(branch.outcomes.len());
                        for outcome in &branch.outcomes {
                            let continuation = match outcome.successor {
                                Some(successor) => values[successor].as_ref()
                                    .ok_or("resting successor valued out of order")?,
                                None => &ValueVector::zero(),
                            };
                            outcomes.push((outcome.probability, outcome.reward.add(continuation)?));
                        }
                        let value = ValueVector::conditional_mixture_iter(
                            outcomes.iter().map(|(probability, value)| (*probability, value)),
                        )?;
                        mixed.push((branch.probability, value));
                    }
                    ValueVector::conditional_mixture_iter(mixed.iter().map(|(probability, value)| (*probability, value)))?
                }
            };
            values[index] = Some(value);
        }
        let measured_back = backward_started.elapsed().as_nanos() as f64 / nodes.len().max(1) as f64;
        UNIT_COSTS.with(|costs| costs.set((stop_ns, measured_back)));
        EXPANSION_COST.with(|costs| costs.set((expand_ns, expand_children)));
        root_nodes.into_iter()
            .map(|index| values[index].clone().ok_or_else(|| "resting root was not valued".into()))
            .collect()
    }

    /// The branches of one state, or the value where expansion stops.
    fn expand(&self, state: &RestingState, reach: f64, work: &mut dyn SolverWork) -> Result<Expansion> {
        if state.orders.is_empty() {
            return Ok(Expansion::Terminal(ValueVector::zero()));
        }
        if self.values.is_none() || reach * self.value_scale(state)? <= self.tolerance {
            return Ok(Expansion::Terminal(self.stopped_value(state, work)?));
        }
        if state.orders.iter().filter(|order| order.side > 0).count() > 1
            || state.orders.iter().filter(|order| order.side < 0).count() > 1
        {
            return Err("Unknown: resting propagation supports one order on each side".into());
        }
        // A touch that now crosses or locks an own order leaves the kernel's
        // domain: expansion stops there.
        if state.touch.bid_ticks >= state.touch.ask_ticks || state.orders.iter().any(|order| {
            (order.side > 0 && order.price_ticks >= state.touch.ask_ticks)
                || (order.side < 0 && order.price_ticks <= state.touch.bid_ticks)
        }) {
            return Ok(Expansion::Terminal(self.stopped_value(state, work)?));
        }
        // Before the deadline the rows end at the review; after it, every
        // order has a cancel in flight and one step spans the cancel law.
        if self.cancel_uninformative(state) {
            return Ok(Expansion::Terminal(self.stopped_value(state, work)?));
        }
        let (latest, earliest) = if state.after_deadline {
            match self.cancel_grid.last().copied().filter(|seconds| *seconds > 0.0) {
                Some(step) => (step, step),
                None => return Ok(Expansion::Terminal(self.stopped_value(state, work)?)),
            }
        } else {
            let horizon = self.cut.horizon_seconds;
            let latest = horizon - state.elapsed_seconds.lower;
            let earliest = horizon - state.elapsed_seconds.upper;
            if earliest <= 0.0 || latest <= 0.0 {
                return Ok(Expansion::Terminal(self.stopped_value(state, work)?));
            }
            (latest, earliest)
        };
        let offset_ns = (state.elapsed_seconds.lower * 1e9).floor() as u64;
        let input = KernelInput {
            now_ns: self.cut.now_ns.saturating_add(offset_ns),
            memory_h: &state.memory_h,
            memory_error_by_decay: &state.memory_error_by_decay,
            inventory_lots: state.inventory_lots,
            touch: state.touch.clone(),
            orders: state.orders.clone(),
            horizon_seconds: latest,
            capital_money: 0.0,
            requests: 0.0,
            ..self.cut.clone()
        };
        let mut kernel = InventoryReviewKernel::new(&input, work)?;
        record(|stats| stats.kernels = stats.kernels.saturating_add(1));
        let rows = kernel.structural_rows(&input, earliest, work)?;
        let lots = state.orders.iter().map(|order| order.remaining_lots.unsigned_abs()).sum::<u64>();
        let price = state.orders.iter().map(|order| order.price_ticks).max().unwrap_or(0);
        let margin = super::kernel::gross_capital_money(self.contract, self.cut.mark_support_ticks, price, lots)?;
        let mut query = self.values.map(InventoryQuery::new);
        let mut branches = Vec::with_capacity(rows.len());
        reserve_solver_items::<Branch>(work, rows.len())?;
        for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
            work.charge(1)?;
            let mut base = ValueVector::zero();
            base.resources[CAPITAL_SECONDS] = row.elapsed_seconds.scale(margin)?.max(Interval::point(0.0));
            let mut moved = self.advance(state, row)?;
            if row.event == EventTag::Horizon && !state.after_deadline {
                // The review deadline: cancel what rests, one request each.
                let age = self.round_age(Interval::point(0.0))?;
                let owed = moved.orders.iter().filter(|order| moved.cancel_age(&order.key).is_none())
                    .map(|order| InFlightCancel { key: order.key.clone(), age, live_at: age }).collect::<Vec<_>>();
                base.resources[REQUESTS] = Interval::from_integer(owed.len() as i128);
                moved.cancels.extend(owed);
                moved.cancels.sort_by(|a, b| a.key.cmp(&b.key));
                moved.after_deadline = true;
                self.reprice_queue(&mut moved);
                branches.push((row.probability, self.settle_cancels(moved, Interval::point(1.0), base)?));
                continue;
            }
            let hit = match (row.event, row.aggregate_channel) {
                (EventTag::AggregateTrade { aggressor }, Some(channel)) => row.fills.first()
                    .filter(|fill| input.orders[fill.order].side == -aggressor)
                    .map(|fill| (fill.order, channel)),
                _ => None,
            };
            let mut outcomes = Vec::new();
            match hit {
                None => {
                    self.reprice_queue(&mut moved);
                    outcomes.extend(self.settle_cancels(moved, Interval::point(1.0), base)?);
                }
                Some((order_index, channel)) => {
                    let order = &input.orders[order_index];
                    // A cancel effective before the event leaves nothing to
                    // serve: the order rests at the event with probability
                    // S(b)/S(a), given it rested at the branch's age a.
                    let live = match state.cancel(&order.key) {
                        Some(cancel) => {
                            let at_event = cancel.age.add(row.time_support_seconds)?;
                            (1.0 - self.conditional_cancel(cancel.live_at, at_event).lower).next_up().min(1.0)
                        }
                        None => 1.0,
                    };
                    let tails = (1..=order.remaining_lots).map(|lots| kernel.structural_tail(channel, order.ahead_lots, lots))
                        .collect::<Result<Vec<_>>>()?;
                    let mut monotone: Vec<Interval> = Vec::with_capacity(tails.len());
                    for tail in tails {
                        let upper = monotone.last().map_or(tail.upper, |previous| tail.upper.min(previous.upper));
                        let upper = Interval::point(upper).mul(Interval::point(live))?.probability()?.upper;
                        let lower = if live < 1.0 { 0.0 } else { tail.lower.min(upper) };
                        monotone.push(Interval::new(lower, upper)?);
                    }
                    reserve_solver_items::<(Interval, ValueVector, Option<RestingState>)>(work, monotone.len() + 1)?;
                    for lots in 0..=order.remaining_lots {
                        work.charge(1)?;
                        let at_least = if lots == 0 { Interval::point(1.0) } else { monotone[lots as usize - 1] };
                        let more = monotone.get(lots as usize).copied().unwrap_or(Interval::point(0.0));
                        let probability = Interval::new(
                            (at_least.lower - more.upper).max(0.0),
                            (at_least.upper - more.lower).min(1.0).max(0.0),
                        )?;
                        if probability.upper <= 0.0 {
                            continue;
                        }
                        let mut successor = moved.clone();
                        let signed = i64::from(order.side) * lots;
                        successor.inventory_lots = state.inventory_lots.checked_add(signed)
                            .ok_or("resting successor inventory overflow")?;
                        let filled = successor.orders.iter_mut().find(|peer| peer.key == order.key)
                            .ok_or("resting fill lost its order")?;
                        filled.remaining_lots -= lots;
                        // Service reached this order only after the queue ahead.
                        filled.ahead_lots = if lots > 0 { Interval::point(0.0) }
                            else { Interval::new(0.0, filled.ahead_lots.upper)? };
                        successor.orders.retain(|peer| peer.remaining_lots > 0);
                        let kept: Vec<OrderKey> = successor.orders.iter().map(|peer| peer.key.clone()).collect();
                        successor.cancels.retain(|cancel| kept.contains(&cancel.key));
                        self.reprice_queue(&mut successor);
                        let mut reward = base.add(&self.fill_reward(order, lots, successor.elapsed_seconds)?)?;
                        if lots > 0 {
                            let query = query.as_mut().ok_or("resting fill lacks the inventory continuation")?;
                            let remaining = Interval::point(self.operating_seconds).sub(successor.elapsed_seconds)?;
                            let remaining = Interval::new(remaining.lower.max(0.0), remaining.upper.max(0.0))?;
                            let after = query.evaluate_with_work((successor.inventory_lots, successor.inventory_lots), remaining, work)?;
                            let before = query.evaluate_with_work((state.inventory_lots, state.inventory_lots), remaining, work)?;
                            reward = reward.add(&after.sub(&before)?)?;
                        }
                        outcomes.extend(self.settle_cancels(successor, probability, reward)?);
                    }
                }
            }
            branches.push((row.probability, outcomes));
        }
        Ok(Expansion::Branches(branches))
    }

    /// Split an outcome on which cancels in flight have become effective by
    /// the end of the row. Each cancel's removal mass is conditional on the
    /// branch's last age at which the order still rested (see
    /// `conditional_cancel`); a surviving order is conditioned on resting at
    /// the new age. Nothing establishes that the cancels, or a cancel and the
    /// fill outcome `probability` of the same row, are conditionally
    /// independent, so each joint outcome carries the Fréchet bounds of its n
    /// events: max(0, Σ lower − (n − 1)) ≤ P(∩ E) ≤ min upper.
    #[allow(clippy::type_complexity)]
    fn settle_cancels(
        &self, mut state: RestingState, probability: Interval, reward: ValueVector,
    ) -> Result<Vec<(Interval, ValueVector, Option<RestingState>)>> {
        let mut uncertain = Vec::new();
        let mut removed = Vec::new();
        for cancel in &mut state.cancels {
            let effective = self.conditional_cancel(cancel.live_at, cancel.age);
            if effective.upper <= 0.0 {
                cancel.live_at = cancel.age;
            } else if effective.lower >= 1.0 {
                removed.push(cancel.key.clone());
            } else {
                uncertain.push((cancel.key.clone(), effective));
            }
        }
        state.orders.retain(|order| !removed.contains(&order.key));
        state.cancels.retain(|cancel| !removed.contains(&cancel.key));
        if uncertain.len() >= usize::BITS as usize - 1 {
            return Err("resting propagation has too many cancels in flight".into());
        }
        let events = uncertain.len() as f64;
        let mut outcomes = Vec::with_capacity(1 << uncertain.len());
        for atom in 0..1usize << uncertain.len() {
            let mut lower_sum = probability.lower;
            let mut upper = probability.upper;
            let mut next = state.clone();
            for (index, (key, effective)) in uncertain.iter().enumerate() {
                let event = if atom >> index & 1 == 1 {
                    next.orders.retain(|order| &order.key != key);
                    next.cancels.retain(|cancel| &cancel.key != key);
                    *effective
                } else {
                    if let Some(cancel) = next.cancels.iter_mut().find(|cancel| &cancel.key == key) {
                        cancel.live_at = cancel.age;
                    }
                    Interval {
                        lower: (1.0 - effective.upper).next_down().max(0.0),
                        upper: (1.0 - effective.lower).next_up().min(1.0),
                    }
                };
                lower_sum = (lower_sum + event.lower).next_down();
                upper = upper.min(event.upper);
            }
            if upper <= 0.0 {
                continue;
            }
            let lower = (lower_sum - events).next_down().clamp(0.0, upper);
            outcomes.push((Interval::new(lower, upper)?, reward.clone(), Some(next)));
        }
        Ok(outcomes)
    }

    /// Expected Mark at a marking time `elapsed` after the cut: the cut Mark
    /// plus the expected change. The Official Mark law bounds the change's
    /// second moment over that time, so |E[M′ − M]| ≤ sqrt(E[dM²])
    /// (Cauchy–Schwarz); with drift evidence it also lies in the drift
    /// interval over that time (§3.4: α(u) with its uncertainty). As for the
    /// inventory review rows these are the law's estimates, not pathwise
    /// bounds. Without a usable law the whole Mark support applies.
    fn expected_mark(&self, elapsed: Interval) -> Interval {
        let support = self.cut.mark_support_ticks;
        let estimate = (|| -> Result<Interval> {
            let second = self.cut.mark_variation.for_review(elapsed)?;
            if !(second.upper.is_finite() && second.upper >= 0.0) {
                return Err("unbounded Official Mark second moment".into());
            }
            let mean = Interval::point(second.upper).sqrt()?.upper;
            let mut change = Interval::new(-mean, mean)?;
            if let Some(drift) = self.cut.mark_variation.drift_ticks_per_second {
                let expected = drift.mul(elapsed)?;
                if let Ok(narrowed) = change.clamp(expected.lower, expected.upper) {
                    change = narrowed;
                }
            }
            // The integer cut Mark is the Official Mark rounded down to a tick.
            let mark = Interval::from_integer(i128::from(self.cut.touch.mark_ticks))
                .hull(Interval::from_integer(i128::from(self.cut.touch.mark_ticks) + 1));
            mark.add(change)?.clamp(support.lower, support.upper)
        })();
        estimate.unwrap_or(support)
    }

    /// Expected Mark at the marking of a fill of a resting order of `side`:
    /// the cut Mark plus the Official Mark change measured after public
    /// trades that fill that side (E[ΔM | fill], adverse selection
    /// included). Without that evidence, the unconditional expected Mark.
    fn fill_mark(&self, side: i8, elapsed: Interval) -> Interval {
        let support = self.cut.mark_support_ticks;
        let Some(markout) = self.cut.mark_variation.fill_markout(side, elapsed) else {
            return self.expected_mark(elapsed);
        };
        let mark = Interval::from_integer(i128::from(self.cut.touch.mark_ticks))
            .hull(Interval::from_integer(i128::from(self.cut.touch.mark_ticks) + 1));
        mark.add(markout).and_then(|value| value.clamp(support.lower, support.upper))
            .unwrap_or_else(|_| self.expected_mark(elapsed))
    }

    /// Fill of `lots` relative to marking them at the Mark expected
    /// `elapsed` after the cut, inside the model's Mark support:
    /// side × lots × (E[M′] − p) less Maker fees.
    fn fill_reward(&self, order: &KernelOrder, lots: i64, elapsed: Interval) -> Result<ValueVector> {
        let mut reward = ValueVector::zero();
        if lots == 0 {
            return Ok(reward);
        }
        let quantity = Interval::from_integer(i128::from(lots));
        let price = Interval::from_integer(i128::from(order.price_ticks));
        let edge = self.fill_mark(order.side, elapsed).sub(price)?.scale(f64::from(order.side))?;
        let notional = quantity.mul(price)?.scale(self.cut.money_per_lot_tick)?;
        let slack = quantity.scale(self.fee_quantum)?.upper;
        reward.maker_notional = notional;
        reward.profit = quantity.mul(edge)?.scale(self.cut.money_per_lot_tick)?
            .sub(notional.scale(self.cut.maker_fee_rate)?)?
            .add(Interval::new(-slack, slack)?)?;
        Ok(reward)
    }
}
