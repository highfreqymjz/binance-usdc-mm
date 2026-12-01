//! Event-by-event value of resting orders through the review (final design
//! §6, §8.1): the structural residual of the orders that still rest after a
//! kernel step, relative to the solved inventory continuation H.
//!
//! The state is the inventory, at most one resting order on each side with
//! its generation, remaining quantity and queue-ahead enclosure, the external
//! touch, the elapsed time and an enclosure of the Hawkes memory. Each state
//! is propagated through the same first-arrival review rows the decision uses:
//! an aggregate trade on either aggressor side, a touch shift or the review
//! deadline. One aggregate trade has one aggressor and one price, so a single
//! event fills at most the order it reaches on that side, through the
//! same-price FIFO tails τ_k = P(S ≥ A + k). Across events both sides can
//! fill in any order; their joint inventory path, and with it the bid × ask
//! cross term of the inventory moments, enters through the successor
//! inventory at which H is evaluated after every event. Nothing assumes that
//! the two sides are exclusive over the review or independent.
//!
//! The valued policy keeps the orders until the review deadline and then
//! cancels them, one request each (the cancel option). The Trader re-decides
//! at the review and may do better, so in score this lower-bounds the
//! re-deciding policy. Branches whose reach mass cannot move the value by one
//! ledger cash atom also cancel at that event; this only defines the valued
//! policy more finely and keeps it feasible.
//!
//! Modeling statements, not enclosures:
//! - covariates stay at their cut values within the review, as in the kernel;
//! - after a touch shift the next displayed gap on that side is not
//!   observed; an improvement takes one tick and a recession keeps the gap
//!   shown at the cut;
//! - a cancel at the deadline is valued without its in-flight fills.
use super::interval::Interval;
use super::inventory::{InventoryQuery, InventoryValues, SolverWork, reserve_solver_items};
use super::kernel::{ARRIVAL_BOUNDARIES_NS, EventTag, InventoryReviewKernel, KernelInput, KernelOrder, StepRow};
use super::market::Touch;
use super::reward::{CAPITAL_SECONDS, REQUESTS, ValueVector};
use crate::Result;
use std::collections::HashMap;

/// One resting configuration at an uncertain time after the decision cut.
#[derive(Debug, Clone)]
pub(super) struct RestingState {
    pub inventory_lots: i64,
    pub orders: Vec<KernelOrder>,
    pub touch: Touch,
    /// Seconds since the decision cut.
    pub elapsed_seconds: Interval,
    /// Lower enclosure of the memory at the state's actual time.
    memory_h: Vec<Vec<f64>>,
    /// Width added to every channel's memory in each decay.
    memory_error_by_decay: Vec<f64>,
}

type StateKey = (i64, Vec<(i8, i64, i64, u64, u64)>, (i64, i64, [i64; 2]), (u64, u64));

impl RestingState {
    fn key(&self) -> StateKey {
        let mut orders: Vec<_> = self.orders.iter()
            .map(|order| (order.side, order.price_ticks, order.remaining_lots, order.key.id, order.key.generation))
            .collect();
        orders.sort_unstable();
        (
            self.inventory_lots, orders,
            (self.touch.bid_ticks, self.touch.ask_ticks, self.touch.next_gap_ticks),
            (self.elapsed_seconds.lower.to_bits(), self.elapsed_seconds.upper.to_bits()),
        )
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

struct Node {
    state: RestingState,
    reach: f64,
    /// None for a node that cancels at its own cut.
    branches: Option<Vec<Branch>>,
}

/// Values resting states from one decision cut.
pub(super) struct RestingValuation<'a, 'm> {
    cut: &'a KernelInput<'m>,
    values: Option<&'a InventoryValues>,
    contract: &'a crate::contracts::Contract,
    /// Seconds from the cut to the operating end.
    operating_seconds: f64,
    fee_quantum: f64,
    /// One ledger cash atom.
    tolerance: f64,
    grid: Vec<f64>,
    cache: HashMap<(StateKey, Vec<u64>), ValueVector>,
}

impl<'a, 'm> RestingValuation<'a, 'm> {
    /// `values` is the solved inventory continuation. Without it (while that
    /// continuation is itself being solved) every resting order is cancelled
    /// at the next cut.
    pub(super) fn new(
        cut: &'a KernelInput<'m>, values: Option<&'a InventoryValues>, contract: &'a crate::contracts::Contract,
        operating_end_ns: u64, fee_rounding_scale: u8, tolerance: f64,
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
        Ok(Self {
            cut, values, contract, operating_seconds,
            fee_quantum: 10_f64.powi(-i32::from(fee_rounding_scale)).next_up(),
            tolerance, grid, cache: HashMap::new(),
        })
    }

    /// The successor of a cut-level review row, before applying its fills:
    /// its time, touch and Hawkes memory. Orders and inventory are the
    /// caller's successor under that row's outcome.
    pub(super) fn successor(
        &self, row: &StepRow, inventory_lots: i64, orders: Vec<KernelOrder>,
    ) -> Result<RestingState> {
        let origin = RestingState {
            inventory_lots: self.cut.inventory_lots,
            orders: Vec::new(),
            touch: self.cut.touch.clone(),
            elapsed_seconds: Interval::point(0.0),
            memory_h: self.cut.memory_h.to_vec(),
            memory_error_by_decay: self.cut.memory_error_by_decay.to_vec(),
        };
        let mut next = self.advance(&origin, row)?;
        next.inventory_lots = inventory_lots;
        next.orders = orders;
        reprice_queue(&mut next);
        Ok(next)
    }

    /// Successor time, touch and memory after one row from `state`.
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
            errors[k] = (errors[k] * slowest).next_up() + spread;
            errors[k] = errors[k].next_up();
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
        if row.bid_after_ticks != touch.bid_ticks {
            touch.next_gap_ticks[0] = if row.bid_after_ticks > touch.bid_ticks { 1 } else { touch.next_gap_ticks[0] };
        }
        if row.ask_after_ticks != touch.ask_ticks {
            touch.next_gap_ticks[1] = if row.ask_after_ticks < touch.ask_ticks { 1 } else { touch.next_gap_ticks[1] };
        }
        touch.bid_ticks = row.bid_after_ticks;
        touch.ask_ticks = row.ask_after_ticks;
        Ok(RestingState {
            inventory_lots: state.inventory_lots,
            orders: state.orders.clone(),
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

    /// Cancel every remaining order at this cut: one request each.
    fn cancel_value(state: &RestingState) -> ValueVector {
        let mut value = ValueVector::zero();
        value.resources[REQUESTS] = Interval::from_integer(state.orders.len() as i128);
        value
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
            let states: Vec<_> = pending.iter().map(|(index, _)| roots[*index].clone()).collect();
            let values = self.solve(&states, work)?;
            for ((index, key), value) in pending.into_iter().zip(values) {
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
                    nodes.push(Node { state: root.clone(), reach: 1.0, branches: None });
                    layer.insert(key, nodes.len() - 1);
                    nodes.len() - 1
                }
            };
            root_nodes.push(index);
        }
        let mut current: Vec<usize> = layer.values().copied().collect();
        current.sort_unstable();
        while !current.is_empty() {
            let mut next: HashMap<StateKey, usize> = HashMap::new();
            for &index in &current {
                work.charge(1)?;
                let state = nodes[index].state.clone();
                let reach = nodes[index].reach;
                let Some(expanded) = self.expand(&state, reach, work)? else { continue };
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
                                        nodes.push(Node { state: successor, reach: mass, branches: None });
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
                nodes[index].branches = Some(branches);
            }
            current = next.values().copied().collect();
            current.sort_unstable();
        }
        // Successors are always created after their predecessors.
        let mut values: Vec<Option<ValueVector>> = vec![None; nodes.len()];
        for index in (0..nodes.len()).rev() {
            work.charge(1)?;
            let value = match &nodes[index].branches {
                None => Self::cancel_value(&nodes[index].state),
                Some(branches) => {
                    let mut mixed = Vec::with_capacity(branches.len());
                    for branch in branches {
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
        root_nodes.into_iter()
            .map(|index| values[index].clone().ok_or_else(|| "resting root was not valued".into()))
            .collect()
    }

    /// The branches of one state, or None when the policy cancels here.
    #[allow(clippy::type_complexity)]
    fn expand(
        &self, state: &RestingState, reach: f64, work: &mut dyn SolverWork,
    ) -> Result<Option<Vec<(Interval, Vec<(Interval, ValueVector, Option<RestingState>)>)>>> {
        let horizon = self.cut.horizon_seconds;
        let latest = horizon - state.elapsed_seconds.lower;
        let earliest = horizon - state.elapsed_seconds.upper;
        if state.orders.is_empty() || self.values.is_none() || earliest <= 0.0 || latest <= 0.0
            || reach * self.value_scale(state)? <= self.tolerance
        {
            return Ok(None);
        }
        if state.orders.iter().filter(|order| order.side > 0).count() > 1
            || state.orders.iter().filter(|order| order.side < 0).count() > 1
        {
            return Err("Unknown: resting propagation supports one order on each side".into());
        }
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
        // A touch that now crosses or locks an own order leaves the kernel's
        // domain: the policy cancels there.
        if state.touch.bid_ticks >= state.touch.ask_ticks || state.orders.iter().any(|order| {
            (order.side > 0 && order.price_ticks >= state.touch.ask_ticks)
                || (order.side < 0 && order.price_ticks <= state.touch.bid_ticks)
        }) {
            return Ok(None);
        }
        let mut kernel = InventoryReviewKernel::new(&input, work)?;
        let rows = kernel.structural_rows(&input, earliest, work)?;
        let margin = if state.orders.is_empty() { 0.0 } else {
            let lots = state.orders.iter().map(|order| order.remaining_lots.unsigned_abs()).sum::<u64>();
            let price = state.orders.iter().map(|order| order.price_ticks).max().unwrap_or(0);
            super::kernel::gross_capital_money(self.contract, self.cut.mark_support_ticks, price, lots)?
        };
        let mut query = self.values.map(InventoryQuery::new);
        let mut branches = Vec::with_capacity(rows.len());
        reserve_solver_items::<Branch>(work, rows.len())?;
        for row in rows.iter().filter(|row| row.probability.upper > 0.0) {
            work.charge(1)?;
            let mut base = ValueVector::zero();
            base.resources[CAPITAL_SECONDS] = row.elapsed_seconds.scale(margin)?.max(Interval::point(0.0));
            if row.event == EventTag::Horizon {
                // The review deadline: cancel what rests.
                branches.push((row.probability, vec![(Interval::point(1.0), base.add(&Self::cancel_value(state))?, None)]));
                continue;
            }
            let moved = self.advance(state, row)?;
            let hit = match (row.event, row.aggregate_channel) {
                (EventTag::AggregateTrade { aggressor }, Some(channel)) => row.fills.first()
                    .filter(|fill| input.orders[fill.order].side == -aggressor)
                    .map(|fill| (fill.order, channel)),
                _ => None,
            };
            let mut outcomes = Vec::new();
            match hit {
                None => {
                    let mut successor = moved;
                    reprice_queue(&mut successor);
                    outcomes.push((Interval::point(1.0), base, Some(successor)));
                }
                Some((order_index, channel)) => {
                    let order = &input.orders[order_index];
                    let tails = (1..=order.remaining_lots).map(|lots| kernel.structural_tail(channel, order.ahead_lots, lots))
                        .collect::<Result<Vec<_>>>()?;
                    let mut monotone: Vec<Interval> = Vec::with_capacity(tails.len());
                    for tail in tails {
                        let upper = monotone.last().map_or(tail.upper, |previous| tail.upper.min(previous.upper));
                        monotone.push(Interval::new(tail.lower.min(upper), upper)?);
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
                        reprice_queue(&mut successor);
                        let mut reward = base.add(&self.fill_reward(order, lots)?)?;
                        if lots > 0 {
                            let query = query.as_mut().ok_or("resting fill lacks the inventory continuation")?;
                            let remaining = Interval::point(self.operating_seconds).sub(successor.elapsed_seconds)?;
                            let remaining = Interval::new(remaining.lower.max(0.0), remaining.upper.max(0.0))?;
                            let after = query.evaluate_with_work((successor.inventory_lots, successor.inventory_lots), remaining, work)?;
                            let before = query.evaluate_with_work((state.inventory_lots, state.inventory_lots), remaining, work)?;
                            reward = reward.add(&after.sub(&before)?)?;
                        }
                        outcomes.push((probability, reward, Some(successor)));
                    }
                }
            }
            branches.push((row.probability, outcomes));
        }
        Ok(Some(branches))
    }

    /// Fill of `lots` relative to marking them at the review Mark, which lies
    /// in the model's Mark support: side × lots × (M′ − p) less Maker fees.
    fn fill_reward(&self, order: &KernelOrder, lots: i64) -> Result<ValueVector> {
        let mut reward = ValueVector::zero();
        if lots == 0 {
            return Ok(reward);
        }
        let quantity = Interval::from_integer(i128::from(lots));
        let price = Interval::from_integer(i128::from(order.price_ticks));
        let edge = self.cut.mark_support_ticks.sub(price)?.scale(f64::from(order.side))?;
        let notional = quantity.mul(price)?.scale(self.cut.money_per_lot_tick)?;
        let slack = quantity.scale(self.fee_quantum)?.upper;
        reward.maker_notional = notional;
        reward.profit = quantity.mul(edge)?.scale(self.cut.money_per_lot_tick)?
            .sub(notional.scale(self.cut.maker_fee_rate)?)?
            .add(Interval::new(-slack, slack)?)?;
        Ok(reward)
    }
}

/// An order strictly better than the external touch on its side has no
/// external queue ahead. Otherwise the queue ahead can only shrink.
fn reprice_queue(state: &mut RestingState) {
    for order in &mut state.orders {
        let inside = if order.side > 0 { order.price_ticks > state.touch.bid_ticks } else { order.price_ticks < state.touch.ask_ticks };
        order.ahead_lots = if inside { Interval::point(0.0) } else { Interval { lower: 0.0, upper: order.ahead_lots.upper } };
    }
}
