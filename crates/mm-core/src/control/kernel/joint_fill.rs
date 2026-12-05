//! Common-time fill law on a sparse frontier. The market node names the
//! conditional law of the next marked event, including its holding time.
use super::{Result, SolverWork, reserve_solver_buffers, reserve_solver_items};
use crate::contracts::Contract;
use crate::control::{
    interval::{exact_unit_atoms_sum_to_one, ExactUnitMass, Interval},
    reward::{CAPITAL_SECONDS, MakerFee, OperatingConstraints, REQUESTS, ValueVector, execution_cash},
};
use crate::facts::{MARK_EXACT_SCALE, OfficialMark, SETTLED_FUNDING_RATE_SCALE};
use std::collections::BTreeMap;

/// Conditional queue successors for one published trade measure. Keep the
/// quantity class even when FIFO saturates: the price response and the next
/// market state can distinguish classes at identical residual queue depth.
/// The amount is capped only for FIFO; it is not the observed trade size.
pub(super) fn service_atoms(
    law: &super::ServicePmf,
    position: i64,
    work: &mut dyn SolverWork,
    mut visit: impl FnMut(i64, i64, f64) -> Result<()>,
) -> Result<()> {
    if position < 0 {
        return Err("negative FIFO service cap".into());
    }
    let mut emit = |class, service, mass: f64| -> Result<()> {
        work.charge(1)?;
        if !(mass >= 0.0 && mass.is_finite()) {
            return Err("invalid service atom".into());
        }
        if mass > 0.0 {
            visit(class, service, mass)?;
        }
        Ok(())
    };
    emit(0, 0, law.zero)?;
    for &(first, last, unit_mass) in &law.bins {
        if unit_mass == 0.0 {
            continue;
        }
        for service in first..=last.min(position - 1) {
            emit(first, service, unit_mass)?;
        }
        if last >= position {
            let count = i128::from(last) - i128::from(first.max(position)) + 1;
            emit(first, position, count as f64 * unit_mass)?;
        }
    }
    if let Some((first, mut mass, ratio)) = law.tail {
        if !(0.0..1.0).contains(&ratio) {
            return Err("invalid geometric service ratio".into());
        }
        for service in first..position {
            if mass == 0.0 {
                break;
            }
            emit(first, service, mass)?;
            mass *= ratio;
        }
        emit(first, position, mass / (1.0 - ratio))?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Order {
    pub generation: u64,
    pub price_ticks: i64,
    pub ahead: u64,
    pub remaining: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct State {
    /// Index of the full public conditioning state, including the book and
    /// Hawkes memory. Interning may share only identical conditional laws.
    pub market: usize,
    /// Absolute nanoseconds on the same clock as the event and horizon.
    pub time: u64,
    pub orders: [Option<Order>; 2],
    pub pending: [Option<PendingCommand>; 2],
    /// A venue effect has occurred but the command receipt is still owed.
    /// This survives a fill of the replacement or the removal of the old order.
    pub awaiting_receipt: [bool; 2],
    /// Bid and ask fills since this propagation's initial cut.
    pub fills: [u64; 2],
    pub inventory: i64,
    /// The latest Funding settlement included in this path's reward.
    pub last_funding_ns: Option<u64>,
}

/// The command identity and the generation whose venue outcome is expected.
/// For Amend, generation is the proposed replacement; the command kind
/// also keeps the exact generation it targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PendingCommand {
    pub id: u64,
    pub kind: CommandKind,
    pub generation: u64,
    /// Requested limit and remaining lots, net of fills of the old generation.
    pub replacement: Option<RequestedOrder>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct RequestedOrder {
    pub price_ticks: i64,
    pub lots: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CommandKind {
    Post,
    Cancel,
    Amend { previous_generation: u64 },
}

#[derive(Clone, Copy)]
pub(crate) struct Fill {
    pub side: usize,
    pub generation: u64,
    pub price_ticks: i64,
    pub execution_price_atoms: Option<i64>,
    pub lots: u64,
}

#[derive(Clone, Copy)]
pub(crate) enum Change {
    MarkVariation { ticks_squared: f64 },
    /// Economic requests after the initial cut that create no order intent.
    RequestsSent { count: u32 },
    /// Send one economic command and retain its intent until the receipt.
    Send { side: usize, command: PendingCommand },
    /// Native-precision Official Mark in identified event order.
    OfficialMark { exact_atoms: i128 },
    /// Signed cash per long lot conditional on this settlement's Mark and
    /// rate. Its position among changes determines the booked inventory.
    Funding { settlement_ns: u64, per_long_lot: f64 },
    /// Settlement with its marked rate and price in venue precision.
    FundingSettlement { settlement_ns: u64, rate_atoms: i128, mark_exact_atoms: i128 },
    /// Identified removal ahead of the working order at this passive level.
    RemoveAhead {
        side: usize,
        price_ticks: i64,
        lots: u64,
    },
    /// Identified ordinary service at this passive level.
    Serve {
        side: usize,
        price_ticks: i64,
        lots: u64,
    },
    ServeGeneration {
        side: usize,
        generation: u64,
        lots: u64,
    },
    /// One identified Maker execution of an active order generation.
    Execution {
        side: usize,
        generation: u64,
        price_atoms: i64,
        lots: u64,
    },
    Apply {
        side: usize,
        command: u64,
        effect: Effect,
    },
    Receipt {
        side: usize,
        command: u64,
    },
    Resolve {
        side: usize,
        command: u64,
        effect: Effect,
    },
}

#[derive(Clone, Copy)]
pub(crate) enum Effect {
    Reject,
    Cancel,
    Replace(Order),
}

impl PendingCommand {
    fn matches_working(self, order: Option<Order>) -> bool {
        if self.generation == 0 {
            return false;
        }
        match self.kind {
            CommandKind::Post => order.is_none(),
            CommandKind::Cancel => order.is_some_and(|working| working.generation == self.generation),
            CommandKind::Amend { previous_generation } => {
                previous_generation != 0 && previous_generation < self.generation
                    && order.is_some_and(|working| working.generation == previous_generation)
            }
        }
    }

    fn has_valid_intent(self) -> bool {
        match self.kind {
            CommandKind::Cancel => self.replacement.is_none(),
            CommandKind::Post | CommandKind::Amend { .. } => {
                self.replacement.is_some_and(|order| order.price_ticks > 0 && (order.lots > 0 || matches!(self.kind, CommandKind::Amend { .. })))
            }
        }
    }
}

impl State {
    fn settled(&self) -> bool {
        self.orders == [None; 2]
            && self.pending == [None; 2]
            && self.awaiting_receipt == [false; 2]
    }

    fn apply(&mut self, change: Change) -> Result<Option<Fill>> {
        let side = match change {
            Change::MarkVariation { .. } | Change::OfficialMark { .. }
            | Change::Funding { .. } | Change::FundingSettlement { .. }
            | Change::RequestsSent { .. } => return Ok(None),
            Change::Send { side, .. }
            | Change::RemoveAhead { side, .. }
            | Change::Serve { side, .. }
            | Change::ServeGeneration { side, .. }
            | Change::Execution { side, .. }
            | Change::Apply { side, .. }
            | Change::Receipt { side, .. }
            | Change::Resolve { side, .. } => side,
        };
        let order = self
            .orders
            .get_mut(side)
            .ok_or("unknown side of joint event")?;
        if let Change::RemoveAhead { price_ticks, .. } | Change::Serve { price_ticks, .. } = change {
            if price_ticks <= 0 {
                return Err("invalid price of public joint event".into());
            }
            if order.is_none_or(|working| working.price_ticks != price_ticks) {
                return Ok(None);
            }
        }
        if let Change::ServeGeneration { generation, .. } = change
            && order.is_none_or(|working| working.generation != generation)
        {
            return Err("joint service generation mismatch".into());
        }
        match change {
            Change::MarkVariation { .. } | Change::OfficialMark { .. }
            | Change::Funding { .. } | Change::FundingSettlement { .. }
            | Change::RequestsSent { .. } => unreachable!(),
            Change::Send { command, .. } => {
                if self.pending[side].is_some()
                    || !command.matches_working(*order)
                    || !command.has_valid_intent()
                    || command.replacement.is_some_and(|requested| requested.lots == 0)
                {
                    return Err("invalid joint command send".into());
                }
                self.pending[side] = Some(command);
            }
            Change::RemoveAhead { lots, .. } => {
                if let Some(order) = order {
                    order.ahead = order.ahead.saturating_sub(lots);
                }
            }
            Change::Serve { lots, .. }
            | Change::ServeGeneration { lots, .. }
            | Change::Execution { lots, .. } => {
                let Some(working) = order else {
                    if matches!(change, Change::Execution { .. }) {
                        return Err("joint execution has no active generation".into());
                    }
                    return Ok(None);
                };
                let (fill, execution_price_atoms) = if let Change::Execution { generation, price_atoms, .. } = change {
                    if working.generation != generation || price_atoms <= 0
                        || lots == 0 || lots > working.remaining
                    {
                        return Err("joint execution contradicts the working order".into());
                    }
                    working.ahead = 0;
                    (lots, Some(price_atoms))
                } else {
                    let filled = lots.saturating_sub(working.ahead).min(working.remaining);
                    working.ahead = working.ahead.saturating_sub(lots);
                    (filled, None)
                };
                let generation = working.generation;
                let price_ticks = working.price_ticks;
                working.remaining -= fill;
                if !self.awaiting_receipt[side]
                    && let Some(command) = &mut self.pending[side]
                    && matches!(command.kind, CommandKind::Amend { previous_generation } if previous_generation == generation)
                    && let Some(requested) = &mut command.replacement
                {
                    requested.lots = requested.lots.saturating_sub(fill);
                }
                self.fills[side] = self.fills[side]
                    .checked_add(fill)
                    .ok_or("joint fill overflow")?;
                let quantity = i128::from(fill);
                self.inventory = (i128::from(self.inventory)
                    + if side == 0 { quantity } else { -quantity })
                .try_into()
                .map_err(|_| "joint inventory overflow")?;
                if working.remaining == 0 {
                    *order = None;
                }
                return Ok((fill > 0).then_some(Fill {
                    side,
                    generation,
                    price_ticks,
                    execution_price_atoms,
                    lots: fill,
                }));
            }
            Change::Apply {
                command, effect, ..
            }
            | Change::Resolve {
                command, effect, ..
            } => {
                let pending = self.pending[side]
                    .filter(|pending| pending.id == command)
                    .ok_or("joint command generation mismatch")?;
                if self.awaiting_receipt[side] {
                    return Err("joint command generation mismatch".into());
                }
                match effect {
                    Effect::Reject => {}
                    Effect::Cancel => {
                        let cancelled_generation = match pending.kind {
                            CommandKind::Cancel => pending.generation,
                            CommandKind::Amend { previous_generation } => previous_generation,
                            CommandKind::Post => {
                                return Err("joint Post cannot cancel a working generation".into());
                            }
                        };
                        if order.is_some_and(|working| working.generation != cancelled_generation) {
                            return Err("joint cancel effect does not match its generation".into());
                        }
                        *order = None;
                    }
                    Effect::Replace(next) => {
                        let can_replace = match pending.kind {
                            CommandKind::Post => order.is_none(),
                            CommandKind::Cancel => false,
                            CommandKind::Amend { previous_generation } => {
                                previous_generation < next.generation
                                    && order.is_some_and(|old| old.generation == previous_generation)
                            }
                        };
                        if next.price_ticks <= 0
                            || next.remaining == 0
                            || next.generation == 0
                            || next.generation != pending.generation
                            || pending.replacement.is_some_and(|requested| {
                                next.price_ticks != requested.price_ticks || next.remaining != requested.lots
                            })
                            || !can_replace
                        {
                            return Err("invalid replacement generation".into());
                        }
                        *order = Some(next);
                    }
                }
                if matches!(change, Change::Resolve { .. }) {
                    self.pending[side] = None;
                } else {
                    self.awaiting_receipt[side] = true;
                }
            }
            Change::Receipt { command, .. } => {
                if !self.pending[side].is_some_and(|pending| pending.id == command)
                    || !self.awaiting_receipt[side]
                {
                    return Err(
                        "joint receipt precedes its outcome or belongs to another command".into(),
                    );
                }
                self.pending[side] = None;
                self.awaiting_receipt[side] = false;
            }
        }
        Ok(None)
    }
}

pub(crate) struct Event {
    pub mass: f64,
    pub time: u64,
    pub market: usize,
    /// Operations in evidenced venue order, conditional on this single mark.
    /// A Mark move with no identified order relative to same-time fills reads
    /// the common pre-batch inventory and must precede those fills here.
    pub changes: Vec<Change>,
}

/// A single horizon retains residual order and command obligations. Scalar
/// inventory reads are valid only when the other continuation coordinates
/// coincide; callers needing those coordinates can read the states instead.
pub(crate) struct TerminalLaw {
    horizon: u64,
    /// Shared information cut for comparisons. Orders and pending commands
    /// may differ by action, while market, time, and inventory must match.
    opening: Option<(u64, usize, i64)>,
    pub states: BTreeMap<State, f64>,
    /// Expected sum of conditional edge rewards and Funding up to this horizon.
    pub period_reward: f64,
    pub risk: super::super::reward::PathRiskMoments,
    /// Supremum of reachable marked capital responsibility, including
    /// commands not yet effective. This is a hard-resource diagnostic, not
    /// an economic capital charge.
    pub max_legal_capital_atoms: Option<i128>,
    economics: Option<ValueVector>,
    economic_masses: BTreeMap<State, Interval>,
}

/// Conditional facts needed to price the same paths as the stopping law.
pub(crate) struct PathEconomics<'a> {
    pub contract: &'a Contract,
    pub maker_fee: &'a MakerFee,
    pub requests_at_cut: u32,
    pub official_mark: &'a dyn Fn(usize) -> Result<OfficialMark>,
}

impl PathEconomics<'_> {
    const MARK_SCALE: i128 = 10_i128.pow(MARK_EXACT_SCALE as u32);

    fn money_units(&self) -> Result<Interval> {
        Ok(Interval::from_integer(
            10_i128.checked_pow(u32::from(self.contract.money_decimals))
                .ok_or("joint settlement money scale overflow")?,
        ))
    }

    fn notional(&self, price_atoms: i64, lots: u64) -> Result<Interval> {
        Interval::from_integer(self.contract.notional(price_atoms, self.quantity_atoms(lots)?)?)
            .div_positive(self.money_units()?)
    }

    fn quantity_atoms(&self, lots: u64) -> Result<i64> {
        i64::try_from(i128::from(lots) * i128::from(self.contract.units().lot))
            .map_err(|_| "joint quantity atoms overflow".into())
    }

    fn hold(&self, state: &State, margin_mark: i64, elapsed_ns: u64) -> Result<ValueVector> {
        let held = self.quantity_atoms(state.inventory.unsigned_abs())?;
        let position = if state.inventory < 0 { -held } else { held };
        let mut capital = self.contract.position_margin_at_mark(position, margin_mark)?;
        for (side, order) in state.orders.iter().enumerate() {
            let signed_side = if side == 0 { 1 } else { -1 };
            let margin = |ticks: i64, lots: u64| -> Result<i128> {
                let price = ticks.checked_mul(self.contract.units().tick)
                    .ok_or("joint order price overflow")?;
                self.contract.opening_order_margin(
                    position, signed_side, self.quantity_atoms(lots)?, price,
                )
            };
            let working = order.map_or(Ok(0), |order| margin(order.price_ticks, order.remaining))?;
            capital = capital.checked_add(working).ok_or("joint economic capital overflow")?;        }
        let mut value = ValueVector::zero();
        let seconds = Interval::from_integer(i128::from(elapsed_ns))
            .div_positive(Interval::point(1_000_000_000.0))?;
        value.resources[CAPITAL_SECONDS] = Interval::from_integer(capital)
            .div_positive(self.money_units()?)?.mul(seconds)?;
        Ok(value)
    }

    fn legal_capital_atoms(&self, state: &State, margin_mark: i64) -> Result<i128> {
        let held = self.quantity_atoms(state.inventory.unsigned_abs())?;
        let position = if state.inventory < 0 { -held } else { held };
        let mut capital = self.contract.position_margin_at_mark(position, margin_mark)?;
        for (side, order) in state.orders.iter().enumerate() {
            let signed_side = if side == 0 { 1 } else { -1 };
            let margin = |ticks: i64, lots: u64| -> Result<i128> {
                let price = ticks.checked_mul(self.contract.units().tick)
                    .ok_or("joint order price overflow")?;
                self.contract.opening_order_margin(
                    position, signed_side, self.quantity_atoms(lots)?, price,
                )
            };
            let working = order.map_or(Ok(0), |order| margin(order.price_ticks, order.remaining))?;
            let pending = state.pending[side].filter(|_| !state.awaiting_receipt[side]);
            let responsibility = match pending.map(|command| command.kind) {
                Some(CommandKind::Post) => {
                    let requested = pending.and_then(|command| command.replacement)
                        .ok_or("joint pending Post lost its replacement intent")?;
                    working.max(margin(requested.price_ticks, requested.lots)?)
                }
                Some(CommandKind::Amend { .. }) => {
                    let requested = pending.and_then(|command| command.replacement)
                        .ok_or("joint pending Amend lost its replacement intent")?;
                    working.max(margin(requested.price_ticks, requested.lots)?)
                }
                Some(CommandKind::Cancel) | None => working,
            };
            capital = capital.checked_add(responsibility)
                .ok_or("joint legal capital responsibility overflow")?;
        }
        Ok(capital)
    }

    fn mark_value(&self, change_atoms: i128, lots: u64) -> Result<Interval> {
        Interval::from_integer(change_atoms)
            .div_positive(Interval::from_integer(Self::MARK_SCALE))?
            .mul(self.notional(1, lots)?)
    }

    fn funding_cash(&self, inventory: i64, rate_atoms: i128, mark_exact_atoms: i128) -> Result<Interval> {
        if mark_exact_atoms <= 0 {
            return Err("invalid joint Funding settlement Mark".into());
        }
        let rate_scale = 10_i128.pow(u32::from(SETTLED_FUNDING_RATE_SCALE));
        let rate = Interval::from_integer(rate_atoms)
            .div_positive(Interval::from_integer(rate_scale))?;
        self.mark_value(mark_exact_atoms, inventory.unsigned_abs())?
            .mul(rate)?
            .scale(-(inventory.signum() as f64))
    }

    fn mark_move(&self, value: &mut ValueVector, inventory: i64, before: i128, after: i128) -> Result<f64> {
        if after <= 0 {
            return Err("invalid joint Official Mark price".into());
        }
        let change = after - before;
        let move_money = self.mark_value(change, inventory.unsigned_abs())?;
        value.profit = value.profit.add(move_money.scale(f64::from(inventory.signum() as i8))?)?;
        value.running_risk = value.running_risk.add(move_money.square()?)?;
        let ticks = change as f64 / (Self::MARK_SCALE as f64 * self.contract.units().tick as f64);
        Ok(ticks * ticks)
    }

    fn fill(&self, value: &mut ValueVector, mark: i128, fill: Fill) -> Result<()> {
        let limit = fill.price_ticks.checked_mul(self.contract.units().tick)
            .ok_or("joint limit price overflow")?;
        let price = fill.execution_price_atoms.unwrap_or(limit);
        if (fill.side == 0 && price > limit) || (fill.side == 1 && price < limit) {
            return Err("joint execution exceeds its limit price".into());
        }
        let notional = self.notional(price, fill.lots)?;
        let fee = if fill.execution_price_atoms.is_some() {
            self.maker_fee.execution(price, self.quantity_atoms(fill.lots)?)
                .ok_or("joint maker fee is outside its numeric domain")?
        } else {
            // Public service identifies the total fill and leaves the split unknown.
            self.maker_fee.split_lot(fill.price_ticks)
                .ok_or("joint maker fee is outside its numeric domain")?
                .mul(Interval::from_integer(i128::from(fill.lots)))?
        };
        let side = if fill.side == 0 { 1 } else { -1 };
        let edge = mark - i128::from(price) * Self::MARK_SCALE;
        let cash = execution_cash(self.mark_value(edge, fill.lots)?, side, fee)?;
        value.profit = value.profit.add(cash)?;
        value.maker_notional = value.maker_notional.add(notional)?;
        Ok(())
    }
}

impl TerminalLaw {
    fn continuation(
        &self,
        state: &State,
        empty: &mut impl FnMut(&State, u64) -> Result<Interval>,
        disposal: &mut impl FnMut(&State) -> Result<Interval>,
    ) -> Result<Interval> {
        match state.time.cmp(&self.horizon) {
            std::cmp::Ordering::Equal => disposal(state),
            std::cmp::Ordering::Less if state.settled() => empty(state, self.horizon - state.time),
            _ => Err("joint path stopped before settlement or after the deadline".into()),
        }
    }

    /// Score the economic step once and read continuation at each actual stop.
    pub(crate) fn economic_value(
        &self,
        constraints: &OperatingConstraints,
        mut empty: impl FnMut(&State, u64) -> Result<Interval>,
        mut disposal: impl FnMut(&State) -> Result<Interval>,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let mut value = constraints.score(self.economics.as_ref()
            .ok_or("joint stopping law has no economic accounting")?)?;
        work.charge(self.economic_masses.len())?;
        for (state, mass) in &self.economic_masses {
            let continuation = self.continuation(state, &mut empty, &mut disposal)?;
            value = value.add(continuation.mul(*mass)?)?;
        }
        Ok(value)
    }

    /// Compare laws from the same cut and frozen model, with shared market
    /// IDs and continuation coordinates. The caller must use the same
    /// market-ID mapping, economics, constraints, and continuation functions
    /// for both laws. Bound each continuation against its signed mass.
    /// Overlapping uncertain masses alone do not prove cancellation.
    pub(crate) fn economic_difference(
        &self,
        reference: &Self,
        constraints: &OperatingConstraints,
        mut empty: impl FnMut(&State, u64) -> Result<Interval>,
        mut disposal: impl FnMut(&State) -> Result<Interval>,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        if self.horizon != reference.horizon
            || self.opening.is_none()
            || self.opening != reference.opening
        {
            return Err("joint action comparison requires a common market cut and deadline".into());
        }
        let missing = || "joint stopping law has no economic accounting";
        let reward = self.economics.as_ref().ok_or_else(missing)?
            .sub(reference.economics.as_ref().ok_or_else(missing)?)?;
        let mut difference = constraints.score(&reward)?;
        let mut candidate = self.economic_masses.iter().peekable();
        let mut baseline = reference.economic_masses.iter().peekable();
        let zero = Interval::point(0.0);
        loop {
            let (state, positive, negative) = match (candidate.peek(), baseline.peek()) {
                (Some(&a), Some(&b)) if a.0 == b.0 => {
                    candidate.next();
                    baseline.next();
                    (a.0, *a.1, *b.1)
                }
                (Some(&a), Some(&b)) if a.0 < b.0 => {
                    candidate.next();
                    (a.0, *a.1, zero)
                }
                (Some(&a), None) => {
                    candidate.next();
                    (a.0, *a.1, zero)
                }
                (_, Some(&b)) => {
                    baseline.next();
                    (b.0, zero, *b.1)
                }
                (None, None) => break,
            };
            work.charge(1)?;
            let mass = positive.sub(negative)?;
            if mass != zero {
                let continuation = self.continuation(state, &mut empty, &mut disposal)?;
                difference = difference.add(continuation.mul(mass)?)?;
            }
        }
        Ok(difference)
    }

    /// K6 point value for a stopped-work law propagated to the actual
    /// disposal boundary. Before that boundary work must be fully settled.
    /// At the boundary the disposal value receives the full state, including
    /// any remaining obligations. The supplied period reward is already net.
    pub(crate) fn stopped_value(
        &self,
        mut empty: impl FnMut(&State, u64) -> Result<f64>,
        mut disposal: impl FnMut(&State) -> Result<f64>,
        work: &mut dyn SolverWork,
    ) -> Result<f64> {
        if self.economics.is_some() {
            return Err("economic joint law requires interval-valued economic_value".into());
        }
        work.charge(self.states.len())?;
        let mut value = self.period_reward;
        for (state, mass) in &self.states {
            let continuation = if state.time == self.horizon {
                disposal(state)?
            } else if state.time < self.horizon && state.settled() {
                empty(state, self.horizon - state.time)?
            } else {
                return Err("joint path stopped before settlement or after the deadline".into());
            };
            value += mass * continuation;
            if !value.is_finite() {
                return Err("non-finite joint stopping value".into());
            }
        }
        Ok(value)
    }

    pub fn tail(&self, bid: u64, ask: u64) -> f64 {
        self.joint_tail(bid, ask)
    }

    /// P(F_b >= bid, F_a >= ask), read directly from the sparse terminal
    /// distribution. Calling this for selected lot pairs avoids allocating
    /// a dense two-dimensional tail grid.
    pub fn joint_tail(&self, bid: u64, ask: u64) -> f64 {
        self.states
            .iter()
            .filter(|(s, _)| s.fills[0] >= bid && s.fills[1] >= ask)
            .map(|(_, p)| p)
            .sum()
    }

    /// Read selected joint-tail coordinates without constructing a dense
    /// quantity-by-quantity table. Queries are swept against the sparse
    /// terminal fill pairs and share one one-dimensional Fenwick index.
    pub fn joint_tails(
        &self,
        requests: &[(u64, u64)],
        work: &mut dyn SolverWork,
    ) -> Result<Vec<f64>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let state_count = self.states.len();
        reserve_solver_buffers(
            work,
            &[
                (state_count, std::mem::size_of::<(u64, u64, f64)>()),
                (state_count, std::mem::size_of::<u64>()),
                (requests.len(), std::mem::size_of::<usize>()),
                (state_count.saturating_add(1), std::mem::size_of::<f64>()),
                (requests.len(), std::mem::size_of::<f64>()),
            ],
        )?;
        work.charge(
            state_count
                .saturating_add(requests.len())
                .saturating_mul(usize::BITS as usize),
        )?;
        let mut states = Vec::with_capacity(state_count);
        let mut ask_support = Vec::with_capacity(state_count);
        for (state, &mass) in &self.states {
            states.push((state.fills[0], state.fills[1], mass));
            ask_support.push(state.fills[1]);
        }
        states.sort_unstable_by(|left, right| right.0.cmp(&left.0));
        ask_support.sort_unstable();
        ask_support.dedup();
        let mut query_order: Vec<usize> = (0..requests.len()).collect();
        query_order.sort_unstable_by(|&left, &right| {
            requests[right].0.cmp(&requests[left].0)
        });
        let mut tree = vec![0.0; ask_support.len() + 1];
        let mut tails = vec![0.0; requests.len()];
        let mut state_index = 0;
        for query in query_order {
            let (bid, ask) = requests[query];
            while state_index < states.len() && states[state_index].0 >= bid {
                let (_, ask_fill, mass) = states[state_index];
                let coordinate = ask_support
                    .binary_search(&ask_fill)
                    .map_err(|_| "joint tail index lost a terminal fill coordinate")?;
                let mut index = ask_support.len() - coordinate;
                while index < tree.len() {
                    tree[index] += mass;
                    index += index & index.wrapping_neg();
                }
                state_index += 1;
            }
            let first = ask_support.partition_point(|&fill| fill < ask);
            let mut index = ask_support.len() - first;
            let mut mass = 0.0;
            while index > 0 {
                mass += tree[index];
                index &= index - 1;
            }
            tails[query] = mass;
        }
        if tails.iter().any(|mass| !mass.is_finite() || *mass < 0.0) {
            return Err("invalid joint fill tail".into());
        }
        Ok(tails)
    }

    pub fn fill_product(&self) -> f64 {
        self.states
            .iter()
            .map(|(s, p)| p * s.fills[0] as f64 * s.fills[1] as f64)
            .sum()
    }

    pub(crate) fn inventory_second_moment(&self) -> f64 {
        self.states
            .iter()
            .map(|(state, mass)| mass * (state.inventory as f64).powi(2))
            .sum()
    }

    /// State coordinates that are held fixed while reading the inventory
    /// value function. Cumulative fills and net inventory are normalized by
    /// the caller because they are the quantity coordinates of the read.
    fn valuation_state(state: &State, inventory: i64) -> State {
        State {
            fills: [0; 2],
            inventory,
            ..*state
        }
    }

    /// Telescopes the sum of tail times curvature on each occupied fill
    /// rectangle to four reads of the same inventory value function.
    pub fn inventory_cross(
        &self,
        q: i64,
        mut value: impl FnMut(i64) -> Result<f64>,
    ) -> Result<f64> {
        if let Some(first) = self.states.keys().next() {
            if self
                .states
                .keys()
                .any(|s| {
                    (s.time, s.market, s.orders, s.pending, s.awaiting_receipt, s.last_funding_ns)
                        != (
                            first.time,
                            first.market,
                            first.orders,
                            first.pending,
                            first.awaiting_receipt,
                            first.last_funding_ns,
                        )
                })
            {
                return Err(
                    "scalar joint inventory cross needs common terminal time, market, order obligations, and Funding history".into(),
                );
            }
        }
        self.inventory_cross_at(q, |_, inventory| value(inventory))
    }

    /// At a stopped atom all four reads use its own time and market.
    /// This decomposition requires nested quantities with matching obligations.
    pub fn inventory_cross_at(
        &self,
        q: i64,
        mut value: impl FnMut(&State, i64) -> Result<f64>,
    ) -> Result<f64> {
        let mut cross = 0.0;
        for (state, mass) in &self.states {
            let [bid, ask] = state.fills.map(i128::from);
            if bid == 0 || ask == 0 {
                continue;
            }
            let read = |offset: i128| {
                i64::try_from(i128::from(q) + offset)
                    .map_err(|_| "joint inventory coordinate overflow")
            };
            let value_state = Self::valuation_state(state, q);
            let delta = (value(&value_state, read(bid - ask)?)?
                - value(&value_state, read(bid)?)?)
                - (value(&value_state, read(-ask)?)? - value(&value_state, q)?);
            cross += mass * delta;
        }
        if !cross.is_finite() {
            return Err("invalid joint inventory value".into());
        }
        Ok(cross)
    }

    /// The same nested-quantity cross term as `inventory_cross_at`, written
    /// as the joint-tail sum of discrete inventory curvature. Values are
    /// read at each terminal atom's own market and time.
    pub fn inventory_curvature_cross_at(
        &self,
        q: i64,
        value: impl FnMut(&State, i64) -> Result<f64>,
    ) -> Result<f64> {
        // The sum over every (i, j) fill pair telescopes to the four corner
        // reads for each terminal atom. This preserves each atom's actual
        // endpoint coordinates while avoiding an O(F_b F_a) inventory grid.
        self.inventory_cross_at(q, value)
    }
}

/// Events include the no-arrival atom at the requested horizon. A state
/// is settled only at that common time, including any outstanding command.
pub(crate) fn propagate(
    start: State,
    horizon: u64,
    events: impl FnMut(&State) -> Result<Vec<Event>>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    propagate_reward(start, horizon, events, |_, _, _| Ok(0.0), work)
}

/// The edge payoff sees the pre-event inventory, the marked holding time,
/// and the successor obligations. Weight it before merging successors.
/// Funding changes are booked by the kernel; the callback supplies the
/// other reward terms.
pub(crate) fn propagate_reward(
    start: State,
    horizon: u64,
    mut events: impl FnMut(&State) -> Result<Vec<Event>>,
    reward: impl FnMut(&State, &Event, &State) -> Result<f64>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    let mut reward = reward;
    propagate_until(
        [(start, 1.0)],
        horizon,
        |_| false,
        |state, _| events(state),
        |state, event, next, _| reward(state, event, next),
        None,
        work,
    )
}

/// The shared conditional law up to min(settlement, deadline). Each atom
/// retains its stopping time, including a receipt after the last own fill.
pub(crate) fn stopped_work(
    start: State,
    horizon: u64,
    mut events: impl FnMut(&State) -> Result<Vec<Event>>,
    mut reward: impl FnMut(&State, &Event, &State) -> Result<f64>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    stopped_work_from(
        [(start, 1.0)],
        horizon,
        |state, _| events(state),
        |state, event, next, _| reward(state, event, next),
        work,
    )
}

/// Resolve all reachable work from one identified initial law. Initial
/// masses are joint atoms, including the two queue positions and commands.
/// The reward callback omits Funding changes, which the kernel books.
pub(crate) fn stopped_work_from(
    initial: impl IntoIterator<Item = (State, f64)>,
    horizon: u64,
    events: impl FnMut(&State, &mut dyn SolverWork) -> Result<Vec<Event>>,
    reward: impl FnMut(&State, &Event, &State, &[Fill]) -> Result<f64>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    propagate_until(initial, horizon, State::settled, events, reward, None, work)
}

pub(crate) fn economic_review_from(
    initial: impl IntoIterator<Item = (State, f64)>,
    horizon: u64,
    stop_when_settled: bool,
    events: impl FnMut(&State, &mut dyn SolverWork) -> Result<Vec<Event>>,
    economics: &PathEconomics<'_>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    propagate_until(
        initial,
        horizon,
        |state| stop_when_settled && state.settled(),
        events,
        |_, _, _, _| Ok(0.0),
        Some(economics),
        work,
    )
}

fn propagate_until(
    initial: impl IntoIterator<Item = (State, f64)>,
    horizon: u64,
    settled: impl Fn(&State) -> bool,
    mut events: impl FnMut(&State, &mut dyn SolverWork) -> Result<Vec<Event>>,
    mut reward: impl FnMut(&State, &Event, &State, &[Fill]) -> Result<f64>,
    economics: Option<&PathEconomics<'_>>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    // The point mass remains available to the diagnostic consumers. The
    // economic enclosure carries the arithmetic error of the supplied masses.
    let mut frontier = BTreeMap::<(u64, State), (f64, Option<Interval>)>::new();
    let add_mass = |held: &mut (f64, Option<Interval>), point, bound: Option<Interval>| -> Result<()> {
        held.0 += point;
        if let Some(bound) = bound {
            held.1 = Some(held.1.unwrap_or(Interval::point(0.0)).add(bound)?);
        }
        Ok(())
    };
    let (mut count, mut initial_mass) = (0usize, 0.0);
    let mut initial_mass_enclosure = Interval::point(0.0);
    let mut exact_initial_mass = ExactUnitMass::zero();
    let mut initial_time = None;
    let mut common_market = None;
    let mut mixed_markets = false;
    let mut initial_inventory = None;
    for (state, mass) in initial {
        work.charge(1)?;
        if state.time > horizon
            || *initial_time.get_or_insert(state.time) != state.time
            || *initial_inventory.get_or_insert(state.inventory) != state.inventory
            || state.fills != [0; 2]
            || !(0.0..=1.0).contains(&mass)
            || (0..2).any(|side| state.awaiting_receipt[side] && state.pending[side].is_none())
            || (0..2).any(|side| {
                state.pending[side].is_some_and(|pending| {
                    if pending.generation == 0 || (economics.is_some() && !pending.has_valid_intent()) {
                        return true;
                    }
                    let generation = state.orders[side].map(|order| order.generation);
                    let awaiting = state.awaiting_receipt[side];
                    match pending.kind {
                        CommandKind::Cancel => generation.is_some_and(|g| g != pending.generation),
                        CommandKind::Post => {
                            generation.is_some_and(|g| !awaiting || g != pending.generation)
                        }
                        CommandKind::Amend { previous_generation } => {
                            previous_generation == 0
                                || previous_generation >= pending.generation
                                || generation.is_some_and(|g| {
                                    g != previous_generation && !(awaiting && g == pending.generation)
                                })
                        }
                    }
                })
            })
            || state
                .orders
                .iter()
                .flatten()
                .any(|order| order.remaining == 0 || order.price_ticks <= 0)
        {
            return Err("invalid initial joint state or mass".into());
        }
        count += 1;
        initial_mass += mass;
        if economics.is_some() && !exact_initial_mass.add(mass) {
            return Err("invalid joint economic initial mass".into());
        }
        initial_mass_enclosure = initial_mass_enclosure.add(Interval::point(mass))?;
        if mass > 0.0 {
            mixed_markets |= *common_market.get_or_insert(state.market) != state.market;
            let entry = frontier.entry((state.time, state));
            if matches!(entry, std::collections::btree_map::Entry::Vacant(_)) {
                reserve_solver_items::<((u64, State), (f64, Option<Interval>))>(work, 1)?;
            }
            add_mass(entry.or_default(), mass, economics.map(|_| Interval::point(mass)))?;
        }
    }
    if !initial_mass.is_finite() || (initial_mass - 1.0).abs() > 16.0 * f64::EPSILON * count as f64
    {
        return Err("initial joint mass does not sum to one".into());
    }
    if economics.is_some() && !initial_mass_enclosure.contains(1.0) {
        return Err("joint economic initial masses do not enclose unit mass".into());
    }
    if economics.is_some() && !exact_initial_mass.is_one() {
        return Err("joint economic initial masses are not exactly normalized".into());
    }
    let mut terminal = BTreeMap::new();
    let mut economic_masses = BTreeMap::new();
    let mut fills = Vec::new();
    let mut period_reward = 0.0;
    let mut risk = super::super::reward::PathRiskMoments::ZERO;
    let mut max_legal_capital_atoms = None;
    let mut economic_value = economics.map(|economics| {
        let mut value = ValueVector::zero();
        value.resources[REQUESTS] = Interval::point(f64::from(economics.requests_at_cut));
        value
    });
    while let Some(((_, state), (mass, mass_bound))) = frontier.pop_first() {
        work.charge(1)?;
        let opening_mark = economics.map(|model| (model.official_mark)(state.market)).transpose()?;
        if opening_mark.as_ref().is_some_and(|mark| !mark.valid()) {
            return Err("invalid joint opening Official Mark".into());
        }
        let exact_mark = opening_mark.as_ref().map(OfficialMark::exact_atoms).transpose()?;
        if let (Some(model), Some(mark)) = (economics, opening_mark.as_ref()) {
            let responsibility = model.legal_capital_atoms(&state, mark.margin_atoms()?)?;
            max_legal_capital_atoms = Some(max_legal_capital_atoms.map_or(responsibility, |value: i128| value.max(responsibility)));
        }
        if state.time == horizon || settled(&state) {
            reserve_solver_items::<(State, f64)>(work, 1)?;
            terminal.insert(state, mass);
            if let Some(bound) = mass_bound {
                reserve_solver_items::<(State, Interval)>(work, 1)?;
                economic_masses.insert(state, bound);
            }
            continue;
        }
        let rows = events(&state, work)?;
        work.charge(rows.len())?;
        let total: f64 = rows.iter().map(|row| row.mass).sum();
        if !total.is_finite() || (total - 1.0).abs() > 16.0 * f64::EPSILON * rows.len() as f64 {
            return Err("joint event mass does not sum to one".into());
        }
        if economics.is_some()
            && (!Interval::sum(rows.iter().map(|row| Interval::point(row.mass)))?.contains(1.0)
                || !exact_unit_atoms_sum_to_one(rows.iter().map(|row| row.mass)))
        {
            return Err("joint economic event masses do not enclose unit mass".into());
        }
        for row in rows {
            if !(0.0..=1.0).contains(&row.mass) || row.time <= state.time || row.time > horizon {
                return Err("invalid joint event mass or holding time".into());
            }
            if row.mass == 0.0 {
                continue;
            }
            let mut next = State {
                time: row.time,
                market: row.market,
                ..state
            };
            work.charge(row.changes.len())?;
            fills.clear();
            let weight = mass * row.mass;
            if weight == 0.0 {
                return Err("positive joint path mass underflowed".into());
            }
            let weight_bound = mass_bound
                .map(|bound| bound.scale(row.mass).map(|weight| weight.max(Interval::point(0.0))))
                .transpose()?;
            let mut funding = 0.0;
            let mut mark = exact_mark;
            let mut edge = economics.zip(opening_mark.as_ref())
                .map(|(model, mark)| model.hold(&state, mark.margin_atoms()?, row.time - state.time))
                .transpose()?;
            for &change in &row.changes {
                if let Change::RequestsSent { count } = change {
                    let Some(edge) = &mut edge else {
                        return Err("joint request charge requires economic accounting".into());
                    };
                    edge.resources[REQUESTS] = edge.resources[REQUESTS]
                        .add(Interval::point(f64::from(count)))?;
                    continue;
                }
                if let Change::FundingSettlement { settlement_ns, rate_atoms, mark_exact_atoms } = change {
                    let (Some(model), Some(edge)) = (economics, &mut edge) else {
                        return Err("marked Funding settlement requires joint economic accounting".into());
                    };
                    if settlement_ns != row.time || next.last_funding_ns.is_some_and(|booked| settlement_ns <= booked) {
                        return Err("invalid or repeated joint Funding settlement".into());
                    }
                    let cash = model.funding_cash(next.inventory, rate_atoms, mark_exact_atoms)?;
                    edge.profit = edge.profit.add(cash)?;
                    next.last_funding_ns = Some(settlement_ns);
                    continue;
                }
                if let Change::Funding { settlement_ns, per_long_lot } = change {
                    if settlement_ns != row.time
                        || !per_long_lot.is_finite()
                        || next.last_funding_ns.is_some_and(|booked| settlement_ns <= booked)
                    {
                        return Err("invalid or repeated joint Funding settlement".into());
                    }
                    next.last_funding_ns = Some(settlement_ns);
                    if let Some(edge) = &mut edge {
                        let cash = Interval::from_integer(i128::from(next.inventory)).scale(per_long_lot)?;
                        edge.profit = edge.profit.add(cash)?;
                    } else {
                        funding += per_long_lot * next.inventory as f64;
                    }
                    continue;
                }
                if let Change::OfficialMark { exact_atoms } = change {
                    let (Some(model), Some(edge), Some(before)) = (economics, &mut edge, mark) else {
                        return Err("joint Official Mark change requires economic accounting".into());
                    };
                    let variance = model.mark_move(edge, next.inventory, before, exact_atoms)?;
                    risk.add(next.fills[0] as f64, next.fills[1] as f64, weight * variance)?;
                    mark = Some(exact_atoms);
                    continue;
                }
                if let Change::MarkVariation { ticks_squared } = change {
                    if economics.is_some() {
                        return Err("joint economic path requires ordered Official Mark prices".into());
                    }
                    if !ticks_squared.is_finite() || ticks_squared < 0.0 {
                        return Err("invalid joint Official Mark variation".into());
                    }
                    risk.add(
                        next.fills[0] as f64,
                        next.fills[1] as f64,
                        weight * ticks_squared,
                    )?;
                    continue;
                }
                let fill = next.apply(change)?;
                if matches!(change, Change::Send { .. }) && let Some(edge) = &mut edge {
                    edge.resources[REQUESTS] = edge.resources[REQUESTS].add(Interval::point(1.0))?;
                }
                if let Some(fill) = fill {
                    if let (Some(model), Some(edge), Some(mark)) = (economics, &mut edge, mark) {
                        model.fill(edge, mark, fill)?;
                        continue;
                    }
                    if fills.len() == fills.capacity() {
                        reserve_solver_items::<Fill>(work, fills.capacity().max(1))?;
                        fills.reserve_exact(fills.capacity().max(1));
                    }
                    fills.push(fill);
                }
            }
            if let (Some(model), Some(total), Some(edge)) = (economics, &mut economic_value, edge) {
                if mark != Some((model.official_mark)(next.market)?.exact_atoms()?) {
                    return Err("joint Official Mark changes do not match the successor".into());
                }
                let bound = weight_bound.ok_or("joint economic path weight is missing")?;
                *total = total.add(&edge.scale(bound)?)?;
            } else {
                period_reward += weight * (funding + reward(&state, &row, &next, &fills)?);
                if !period_reward.is_finite() {
                    return Err("invalid joint period reward".into());
                }
            }
            let entry = frontier.entry((next.time, next));
            if matches!(entry, std::collections::btree_map::Entry::Vacant(_)) {
                reserve_solver_items::<((u64, State), (f64, Option<Interval>))>(work, 1)?;
            }
            add_mass(entry.or_default(), weight, weight_bound)?;
        }
    }
    Ok(TerminalLaw {
        horizon,
        opening: if mixed_markets {
            None
        } else {
            initial_time.zip(common_market).zip(initial_inventory)
                .map(|((time, market), inventory)| (time, market, inventory))
        },
        states: terminal,
        period_reward,
        risk,
        max_legal_capital_atoms,
        economics: economic_value,
        economic_masses,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn start() -> State {
        State {
            market: 0,
            time: 0,
            orders: [Some(Order {
                generation: 1,
                price_ticks: 100,
                ahead: 0,
                remaining: 1,
            }); 2],
            pending: [None; 2],
            awaiting_receipt: [false; 2],
            fills: [0; 2],
            inventory: 0,
            last_funding_ns: None,
        }
    }

    #[test]
    fn cross_uses_the_time_of_each_settled_pair() {
        let mut budget = usize::MAX;
        let law = stopped_work(
            start(),
            4,
            |_| {
                Ok([1, 3]
                    .into_iter()
                    .map(|time| Event {
                        time,
                        mass: 0.5,
                        market: 0,
                        changes: vec![
                            Change::Serve { side: 0, price_ticks: 100, lots: 1 },
                            Change::Serve { side: 1, price_ticks: 100, lots: 1 },
                        ],
                    })
                    .collect())
            },
            |_, _, _| Ok(0.0),
            &mut budget,
        )
        .unwrap();
        assert_eq!(law.tail(1, 1), 1.0);
        assert!(law.inventory_cross(0, |q| Ok(-q.pow(2) as f64)).is_err());
        let cross = law
            .inventory_cross_at(0, |s, q| Ok(-(s.time as f64) * q.pow(2) as f64))
            .unwrap();
        assert_eq!(cross, 4.0);
    }

    #[test]
    fn cutoff_uses_disposal_for_both_settled_and_outstanding_orders() {
        let mut state = start();
        state.orders[1] = None;
        let mut budget = usize::MAX;
        let law = stopped_work(
            state,
            4,
            |_| Ok([(1, true), (4, true), (4, false)].into_iter().map(|(time, fill)| Event {
                mass: if time == 1 { 0.5 } else { 0.25 },
                time,
                market: 0,
                changes: if fill { vec![Change::Serve { side: 0, price_ticks: 100, lots: 1 }] } else { vec![] },
            }).collect()),
            |_, _, _| Ok(2.0),
            &mut budget,
        ).unwrap();

        let value = law.stopped_value(
            |end, remaining| {
                assert!(end.settled());
                assert_eq!(remaining, 3);
                Ok(6.0)
            },
            |end| {
                assert_eq!(end.time, 4);
                Ok(if end.settled() { 4.0 } else { -8.0 })
            },
            &mut budget,
        ).unwrap();
        assert_eq!(value, 4.0);
        assert!(law.stopped_value(
            |_, _| Ok(6.0),
            |end| if end.settled() { Ok(4.0) } else { Err("missing disposal value".into()) },
            &mut budget,
        ).is_err());
    }

    #[test]
    fn unanswered_cancel_costs_one_second_even_without_fills() {
        let state = State {
            orders: [start().orders[0], None],
            pending: [
                Some(PendingCommand {
                    id: 7,
                    kind: CommandKind::Cancel,
                    generation: 1,
                    replacement: None,
                }),
                None,
            ],
            ..start()
        };
        let horizon = 4;
        let mut budget = usize::MAX;
        let law = stopped_work(
            state,
            horizon,
            |s| {
                assert_eq!(s.time, 0);
                Ok(vec![Event {
                    mass: 1.0,
                    time: 1,
                    market: 0,
                    changes: vec![Change::Resolve {
                        side: 0,
                        command: 7,
                        effect: Effect::Cancel,
                    }],
                }])
            },
            |_, _, _| Ok(0.0),
            &mut budget,
        )
        .unwrap();
        let empty_value = |remaining: u64| remaining as f64;
        let stopped = law.stopped_value(
            |_, remaining| Ok(empty_value(remaining)),
            |_| unreachable!("the cancellation settled before the deadline"),
            &mut budget,
        ).unwrap();
        assert_eq!(stopped - empty_value(horizon), -1.0);
    }

    #[test]
    fn merging_equal_terminal_states_preserves_holding_cost() {
        let mut budget = usize::MAX;
        let law = propagate_reward(
            start(),
            4,
            |s| {
                let service = |time, side, mass| Event {
                    time,
                    mass,
                    market: 0,
                    changes: vec![Change::Serve { side, price_ticks: 100, lots: 1 }],
                };
                if s.time == 0 {
                    Ok(vec![service(1, 0, 0.5), service(3, 0, 0.5)])
                } else {
                    Ok(vec![service(4, 1, 1.0)])
                }
            },
            |s, event, _| Ok(-(s.inventory.pow(2) as f64) * (event.time - s.time) as f64),
            &mut budget,
        )
        .unwrap();
        assert_eq!(law.states.len(), 1);
        assert_eq!(law.states.keys().next().unwrap().inventory, 0);
        assert_eq!(law.period_reward, -2.0);
    }

    #[test]
    fn partial_fill_before_command_effect_changes_the_same_time_value() {
        let old = Order {
            generation: 1,
            price_ticks: 100,
            ahead: 1,
            remaining: 3,
        };
        let replacement = Order {
            generation: 2,
            price_ticks: 101,
            ahead: 2,
            remaining: 2,
        };
        let value = |effect: Option<Effect>| {
            let mut state = start();
            state.orders[0] = Some(old);
            state.pending[0] = effect.map(|effect| PendingCommand {
                id: 7,
                kind: if matches!(effect, Effect::Cancel) {
                    CommandKind::Cancel
                } else {
                    CommandKind::Amend { previous_generation: old.generation }
                },
                generation: if matches!(effect, Effect::Cancel) {
                    old.generation
                } else {
                    replacement.generation
                },
                replacement: None,
            });
            let mut budget = usize::MAX;
            let law = propagate(
                state,
                3,
                |s| {
                    let changes = match s.time {
                        0 => vec![Change::Serve { side: 0, price_ticks: 100, lots: 2 }],
                        1 => effect
                            .into_iter()
                            .map(|effect| Change::Resolve {
                                side: 0,
                                command: 7,
                                effect,
                            })
                            .collect(),
                        _ => vec![
                            Change::RemoveAhead {
                                side: 0, price_ticks: s.orders[0].map_or(100, |order| order.price_ticks), lots: 1,
                            },
                            Change::Serve {
                                side: 0, price_ticks: s.orders[0].map_or(100, |order| order.price_ticks), lots: 2,
                            },
                        ],
                    };
                    Ok(vec![Event {
                        mass: 1.0,
                        time: s.time + 1,
                        market: 0,
                        changes,
                    }])
                },
                &mut budget,
            )
            .unwrap();
            let (end, mass) = law.states.first_key_value().unwrap();
            assert_eq!(*mass, 1.0);
            assert_eq!(end.pending[0], None);
            assert_eq!(end.inventory, end.fills[0] as i64);
            -end.inventory.pow(2)
        };
        assert_eq!(value(None), -9);
        assert_eq!(value(Some(Effect::Reject)), -9);
        assert_eq!(value(Some(Effect::Cancel)), -1);
        assert_eq!(value(Some(Effect::Replace(replacement))), -4);
    }

    #[test]
    fn joint_paths_keep_order_price_until_the_fill_cash_is_booked() {
        let mut bid = start();
        bid.orders[1] = None;
        let mut higher_bid = bid;
        higher_bid.orders[0].as_mut().unwrap().price_ticks += 2;
        let mut expanded = 0;
        let mut budget = usize::MAX;
        let law = stopped_work_from(
            [(bid, 0.5), (higher_bid, 0.5)],
            1,
            |state, _| {
                expanded += 1;
                Ok(vec![Event {
                    mass: 1.0,
                    time: 1,
                    market: 0,
                    changes: vec![Change::Serve { side: 0, price_ticks: state.orders[0].unwrap().price_ticks, lots: 1 }],
                }])
            },
            |_, _, _, fills| Ok(-(fills[0].price_ticks as f64) * fills[0].lots as f64),
            &mut budget,
        )
        .unwrap();
        assert_eq!(expanded, 2);
        assert_eq!(law.states.len(), 1);
        assert_eq!(law.period_reward, -101.0);
    }

    #[test]
    fn public_events_at_the_old_price_do_not_serve_a_replacement() {
        let mut state = start();
        state.pending[0] = Some(PendingCommand {
            id: 7,
            kind: CommandKind::Amend { previous_generation: 1 },
            generation: 2,
            replacement: None,
        });
        let replacement = Order { generation: 2, price_ticks: 101, ahead: 1, remaining: 1 };
        state.apply(Change::Apply {
            side: 0, command: 7, effect: Effect::Replace(replacement),
        }).unwrap();
        state.apply(Change::RemoveAhead { side: 0, price_ticks: 100, lots: 1 }).unwrap();
        let fill = state.apply(Change::Serve { side: 0, price_ticks: 100, lots: 2 }).unwrap();
        assert!(fill.is_none());
        assert_eq!(state.orders[0], Some(replacement));
        let fill = state.apply(Change::Serve { side: 0, price_ticks: 101, lots: 2 })
            .unwrap().unwrap();
        assert_eq!((fill.generation, fill.price_ticks, fill.lots), (2, 101, 1));
        assert!(state.awaiting_receipt[0]);
    }

    #[test]
    fn amendment_requires_the_exact_original_generation() {
        let mut state = start();
        state.orders = [Some(Order { generation: 1, price_ticks: 100, ahead: 0, remaining: 1 }), None];
        state.pending[0] = Some(PendingCommand {
            id: 7,
            kind: CommandKind::Amend { previous_generation: 2 },
            generation: 3,
            replacement: None,
        });
        let effect = Change::Resolve {
            side: 0,
            command: 7,
            effect: Effect::Replace(Order { generation: 3, price_ticks: 102, ahead: 0, remaining: 1 }),
        };
        let before = state;
        assert!(state.apply(effect).is_err());
        assert_eq!(state, before);

        let mut budget = usize::MAX;
        assert!(stopped_work(state, 1, |_| unreachable!(), |_, _, _| Ok(0.0), &mut budget)
            .is_err());

        state.pending[0].as_mut().unwrap().kind = CommandKind::Amend { previous_generation: 1 };
        state.apply(Change::ServeGeneration { side: 0, generation: 1, lots: 1 }).unwrap();
        let filled = state;
        assert!(state.apply(effect).is_err());
        assert_eq!(state, filled);
        state.apply(Change::Resolve { side: 0, command: 7, effect: Effect::Reject }).unwrap();
        assert!(state.settled());
        assert_eq!(state.inventory, 1);
    }

    #[test]
    fn applied_post_and_amend_can_resume_while_waiting_for_receipt() {
        for kind in [CommandKind::Post, CommandKind::Amend { previous_generation: 1 }] {
            let mut state = start();
            state.orders = [Some(Order { generation: 2, price_ticks: 101, ahead: 0, remaining: 1 }), None];
            state.pending[0] = Some(PendingCommand { id: 7, kind, generation: 2, replacement: None });
            state.awaiting_receipt[0] = true;
            let mut budget = usize::MAX;
            let law = stopped_work(
                state,
                1,
                |_| Ok(vec![Event {
                    mass: 1.0,
                    time: 1,
                    market: 0,
                    changes: vec![
                        Change::ServeGeneration { side: 0, generation: 2, lots: 1 },
                        Change::Receipt { side: 0, command: 7 },
                    ],
                }]),
                |_, _, _| Ok(0.0),
                &mut budget,
            )
            .unwrap();
            let (end, mass) = law.states.first_key_value().unwrap();
            assert!(end.settled());
            assert_eq!(end.inventory, 1);
            assert_eq!(*mass, 1.0);
        }
    }

    #[test]
    fn funding_books_the_inventory_at_settlement_once() {
        let mut state = start();
        state.orders[1] = None;
        let funding = Change::Funding { settlement_ns: 1, per_long_lot: -2.0 };
        let fill = Change::Serve { side: 0, price_ticks: 100, lots: 1 };
        let mut budget = usize::MAX;
        let value = |changes: Vec<Change>, budget: &mut usize| {
            stopped_work(state, 1, |_| Ok(vec![Event {
                mass: 1.0, time: 1, market: 0, changes: changes.clone(),
            }]), |_, _, _| Ok(0.0), budget)
        };
        assert_eq!(value(vec![funding, fill], &mut budget).unwrap().period_reward, 0.0);
        let law = value(vec![fill, funding], &mut budget).unwrap();
        assert_eq!(law.period_reward, -2.0);
        assert_eq!(law.states.first_key_value().unwrap().0.last_funding_ns, Some(1));
        assert!(value(vec![fill, funding, funding], &mut budget).is_err());
        let later = Change::Funding { settlement_ns: 2, per_long_lot: -2.0 };
        assert!(value(vec![fill, later], &mut budget).is_err());
    }

    #[test]
    fn mark_variation_uses_inventory_at_its_position_in_the_event() {
        let serve = Change::Serve { side: 0, price_ticks: 100, lots: 1 };
        let mark = Change::MarkVariation { ticks_squared: 4.0 };
        for (changes, expected) in [(vec![mark, serve], 0.0), (vec![serve, mark], 4.0)] {
            let mut state = start();
            state.orders = [Some(Order { generation: 1, price_ticks: 100, ahead: 0, remaining: 1 }), None];
            let mut budget = usize::MAX;
            let law = propagate(
                state,
                1,
                |_| Ok(vec![Event { mass: 1.0, time: 1, market: 0, changes: changes.clone() }]),
                &mut budget,
            )
            .unwrap();
            assert_eq!(law.risk.normalized_risk(0.0).unwrap(), expected);
        }
    }

    #[test]
    fn common_mark_selects_the_conditional_second_service() {
        for (both, risk) in [(0.0, 1.0), (0.25, 0.5), (0.5, 0.0)] {
            let mut budget = usize::MAX;
            let law = propagate(
                start(),
                2,
                |state| {
                    let hit = |side| vec![Change::Serve { side, price_ticks: 100, lots: 1 }];
                    if state.time == 0 {
                        return Ok(vec![
                            Event {
                                mass: 0.5,
                                time: 1,
                                market: 1,
                                changes: hit(0),
                            },
                            Event {
                                mass: 0.5,
                                time: 1,
                                market: 0,
                                changes: vec![],
                            },
                        ]);
                    }
                    let ask = if state.market == 1 {
                        2.0 * both
                    } else {
                        1.0 - 2.0 * both
                    };
                    Ok(vec![
                        Event {
                            mass: ask,
                            time: 2,
                            market: 0,
                            changes: hit(1),
                        },
                        Event {
                            mass: 1.0 - ask,
                            time: 2,
                            market: 0,
                            changes: vec![],
                        },
                    ])
                },
                &mut budget,
            )
            .unwrap();
            let expectation =
                |f: fn(&State) -> i64| law.states.iter().map(|(s, p)| p * f(s) as f64).sum::<f64>();
            assert_eq!(law.tail(1, 1), both);
            assert_eq!(law.joint_tail(1, 1), both);
            assert_eq!(law.fill_product(), both);
            assert!(law.inventory_cross(0, |q| Ok(-q.pow(2) as f64)).is_err());
            assert_eq!(
                law.inventory_curvature_cross_at(0, |_, q| Ok(-q.pow(2) as f64))
                    .unwrap(),
                2.0 * both
            );
            assert_eq!(expectation(|s| s.fills[0] as i64), 0.5);
            assert_eq!(expectation(|s| s.fills[1] as i64), 0.5);
            assert_eq!(expectation(|s| (s.fills[0] * s.fills[1]) as i64), both);
            assert_eq!(expectation(|s| s.inventory.pow(2)), risk);
            assert_eq!(expectation(|s| -s.inventory.pow(2)), -risk);
        }
    }
}
