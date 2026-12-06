//! Common-time fill law on a sparse frontier. The market node names the
//! conditional law of the next marked event, including its holding time.
use super::{PublicSuccessorSupport, Result, RowSource, SolverWork, reserve_solver_buffers, reserve_solver_items};
use crate::contracts::Contract;
use crate::control::{
    fill::FillMoments,
    interval::Interval,
    reward::{CAPITAL_SECONDS, MakerFee, MixtureScratch, OperatingConstraints, REQUESTS, ValueVector, execution_cash},
};
use crate::facts::{MARK_EXACT_SCALE, OfficialMark, SETTLED_FUNDING_RATE_SCALE};
use crate::control::inventory::solver_resource_exhausted;
use std::collections::BTreeMap;

/// Conditional queue successors for one published trade measure. Keep the
/// quantity class after FIFO saturates: distinct classes may have different
/// price and memory marks. The geometric suffix is a single exact mass
/// after saturation. A subnormal estimate does not remove support.
pub(super) fn service_atoms(
    law: &super::ServicePmf,
    position: i64,
    work: &mut dyn SolverWork,
    mut visit: impl FnMut(i64, i64, ConditionalMass) -> Result<()>,
) -> Result<()> {
    if position < 0 {
        return Err("negative FIFO service cap".into());
    }
    // This is a single conditional quantity measure given the public
    // trade branch. Condition its stored weights by their one common
    // normalizer; no mass is redistributed between public arrival cells.
    work.charge(law.work())?;
    let normalizer = law.positive_mass_enclosure()?.add(Interval::point(law.zero))?;
    let point_total = law.tail(0);
    if normalizer.lower <= 0.0 || !(point_total.is_finite() && point_total > 0.0) {
        return Err("FIFO service measure has no positive probability normalizer".into());
    }
    let mut emit = |work: &mut dyn SolverWork, class, service, estimate, raw: Interval| -> Result<()> {
        work.charge(1)?;
        raw.validate()?;
        if raw.upper > 0.0 {
            let enclosure = raw.div_positive(normalizer)?.probability()?;
            let mass = ConditionalMass::from_estimate(estimate / point_total, enclosure)?;
            visit(class, service, mass)?;
        }
        Ok(())
    };
    emit(work, 0, 0, law.zero, Interval::point(law.zero))?;
    for &(first, last, unit_mass) in &law.bins {
        if unit_mass == 0.0 {
            continue;
        }
        let unit = Interval::point(unit_mass);
        for service in first..=last.min(position - 1) {
            emit(work, first, service, unit_mass, unit)?;
        }
        if last >= position {
            let count = i128::from(last) - i128::from(first.max(position)) + 1;
            emit(work, first, position, count as f64 * unit_mass, Interval::from_integer(count).mul(unit)?)?;
        }
    }
    if let Some((first, mut estimate, ratio)) = law.tail {
        if !(0.0..1.0).contains(&ratio) {
            return Err("invalid geometric service ratio".into());
        }
        let mut mass = Interval::point(estimate);
        let ratio_bound = Interval::point(ratio);
        for service in first..position {
            if mass.upper == 0.0 {
                break;
            }
            emit(work, first, service, estimate, mass)?;
            estimate *= ratio;
            mass = mass.mul(ratio_bound)?.max(Interval::point(0.0));
        }
        let complement = Interval::point(1.0).sub(ratio_bound)?;
        emit(work, first, position, estimate / (1.0 - ratio), mass.div_positive(complement)?)?;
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
    /// Absolute nanoseconds. For economic cells this is the upper endpoint;
    /// the frontier carries the full support separately.
    pub time: u64,
    pub orders: [Option<Order>; 2],
    pub pending: [Option<PendingCommand>; 2],
    /// Intents retained by Core before request activation.
    pub deferred: [Option<DeferredCommand>; 2],
    /// The known venue outcome and its clock, while the receipt is still owed.
    pub awaiting_receipt: [Option<AwaitingReceipt>; 2],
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

pub(crate) const MAX_COMMAND_DEPENDENCIES: usize = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DeferredCommand {
    pub command: PendingCommand,
    /// Outstanding predecessor identities. Zero is an empty slot.
    pub after_ack: [u64; MAX_COMMAND_DEPENDENCIES],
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CommandOutcome {
    Rejected,
    Removed,
    Installed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AwaitingReceipt {
    pub outcome: CommandOutcome,
    pub outcome_support_ns: [u64; 2],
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
    /// Fixed-inventory, fixed-Mark cash booked by the closing frontier of
    /// the settlement's actual time support.
    FundingRateSupport { window_ns: [u64; 2], rate: Interval, cash: Interval },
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
        match self.kind {
            CommandKind::Post => order.is_none(),
            CommandKind::Cancel => order.is_some_and(|working| working.generation == self.generation),
            CommandKind::Amend { previous_generation } => {
                previous_generation < self.generation
                    && order.is_some_and(|working| working.generation == previous_generation)
            }
        }
    }

    fn matches_observation(self, order: Option<Order>, receipt: Option<AwaitingReceipt>) -> bool {
        let original = match self.kind {
            CommandKind::Post => None,
            CommandKind::Cancel => Some(self.generation),
            CommandKind::Amend { previous_generation } => {
                if previous_generation >= self.generation {
                    return false;
                }
                Some(previous_generation)
            }
        };
        let generation = order.map(|order| order.generation);
        match receipt.map(|receipt| receipt.outcome) {
            Some(CommandOutcome::Removed) => original.is_some() && generation.is_none(),
            Some(CommandOutcome::Installed) => {
                self.kind != CommandKind::Cancel
                    && generation.is_none_or(|generation| generation == self.generation)
            }
            None | Some(CommandOutcome::Rejected) => generation.is_none() || generation == original,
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
    pub(crate) fn settled(&self) -> bool {
        self.orders == [None; 2]
            && self.pending == [None; 2]
            && self.deferred == [None; 2]
            && self.awaiting_receipt == [None; 2]
    }

    /// Maximum remaining fills on one side over the command's feasible
    /// lifecycle. An Amend replaces the old generation, and fills of the
    /// old generation reduce the requested remainder before the replacement
    /// can become live, so the two generations are alternatives rather than
    /// additive exposure.
    pub(crate) fn active_fill_capacity(&self, side: usize) -> Result<u64> {
        let working = self.orders.get(side)
            .ok_or("unknown side of joint fill capacity")?
            .map_or(0, |order| order.remaining);
        let Some(command) = self.pending[side]
            .filter(|_| self.awaiting_receipt[side].is_none())
        else {
            return Ok(working);
        };
        let replacement = command.replacement.map_or(0, |order| order.lots);
        match command.kind {
            CommandKind::Post => working.checked_add(replacement)
                .ok_or_else(|| "joint pending Post fill support overflow".into()),
            CommandKind::Cancel => Ok(working),
            CommandKind::Amend { .. } => Ok(working.max(replacement)),
        }
    }

    fn resolve_dependencies(&mut self, predecessor: u64, confirmed: bool) {
        for side in 0..self.deferred.len() {
            let Some(deferred) = &mut self.deferred[side] else {
                continue;
            };
            if !deferred.after_ack.contains(&predecessor) {
                continue;
            }
            if confirmed {
                for dependency in &mut deferred.after_ack {
                    if *dependency == predecessor {
                        *dependency = 0;
                    }
                }
                deferred.after_ack.sort_unstable();
            } else {
                let abandoned = deferred.command.id;
                self.deferred[side] = None;
                self.resolve_dependencies(abandoned, false);
            }
        }
    }

    fn apply(&mut self, time_support: [u64; 2], change: Change) -> Result<Option<Fill>> {
        let side = match change {
            Change::MarkVariation { .. } | Change::OfficialMark { .. }
            | Change::Funding { .. } | Change::FundingSettlement { .. } | Change::FundingRateSupport { .. }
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
            | Change::Funding { .. } | Change::FundingSettlement { .. } | Change::FundingRateSupport { .. }
            | Change::RequestsSent { .. } => unreachable!(),
            Change::Send { command, .. } => {
                let deferred = self.deferred[side]
                    .filter(|deferred| deferred.command.id == command.id);
                if self.pending[side].is_some()
                    || self.deferred[1 - side].is_some_and(|waiting| waiting.command.id == command.id)
                    || !command.matches_working(*order)
                    || !command.has_valid_intent()
                    || command.replacement.is_some_and(|requested| requested.lots == 0)
                    || deferred.is_some_and(|deferred| {
                        deferred.command != command || deferred.after_ack != [0; MAX_COMMAND_DEPENDENCIES]
                    })
                {
                    return Err("invalid joint command send".into());
                }
                if deferred.is_some() {
                    self.deferred[side] = None;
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
                if self.awaiting_receipt[side].is_none()
                    && let Some(command) = &mut self.pending[side]
                    && matches!(command.kind, CommandKind::Amend { previous_generation } if previous_generation == generation)
                    && let Some(requested) = &mut command.replacement
                {
                    requested.lots = requested.lots.saturating_sub(fill);
                }
                if let Some(deferred) = &mut self.deferred[side]
                    && matches!(deferred.command.kind, CommandKind::Amend { previous_generation } if previous_generation == generation)
                    && let Some(requested) = &mut deferred.command.replacement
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
                if self.awaiting_receipt[side].is_some() {
                    return Err("joint command generation mismatch".into());
                }
                let outcome = match effect {
                    Effect::Reject => CommandOutcome::Rejected,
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
                        CommandOutcome::Removed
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
                            || (next.generation == 0 && !matches!(pending.kind, CommandKind::Post))
                            || next.generation != pending.generation
                            || pending.replacement.is_some_and(|requested| {
                                next.price_ticks != requested.price_ticks || next.remaining != requested.lots
                            })
                            || !can_replace
                        {
                            return Err("invalid replacement generation".into());
                        }
                        *order = Some(next);
                        CommandOutcome::Installed
                    }
                };
                if matches!(change, Change::Resolve { .. }) {
                    self.pending[side] = None;
                    self.resolve_dependencies(command, outcome != CommandOutcome::Rejected);
                } else {
                    self.awaiting_receipt[side] = Some(AwaitingReceipt {
                        outcome,
                        outcome_support_ns: time_support,
                    });
                }
            }
            Change::Receipt { command, .. } => {
                let receipt = self.awaiting_receipt[side]
                    .ok_or("joint receipt precedes its outcome")?;
                if !self.pending[side].is_some_and(|pending| pending.id == command)
                {
                    return Err(
                        "joint receipt precedes its outcome or belongs to another command".into(),
                    );
                }
                self.pending[side] = None;
                self.awaiting_receipt[side] = None;
                self.resolve_dependencies(command, receipt.outcome != CommandOutcome::Rejected);
            }
        }
        Ok(None)
    }
}

#[derive(Clone)]
pub(crate) struct Event {
    pub mass: f64,
    pub time: u64,
    pub market: usize,
    /// Operations in evidenced venue order, conditional on this single mark.
    /// A Mark move with no identified order relative to same-time fills reads
    /// the common pre-batch inventory and must precede those fills here.
    pub changes: Vec<Change>,
}

/// A probability estimate and an enclosure derived from the same conditional
/// measure. The estimate drives diagnostics; the enclosure prices the path.
#[derive(Clone, Copy)]
pub(crate) struct ConditionalMass {
    pub estimate: f64,
    pub enclosure: Interval,
}

impl ConditionalMass {
    /// Keep the integration enclosure intact. For diagnostics project a
    /// finite point estimate onto it when the independent calculation
    /// rounded outside the enclosure or underflowed.
    pub(super) fn from_estimate(estimate: f64, enclosure: Interval) -> Result<Self> {
        let enclosure = enclosure.probability()?;
        if !estimate.is_finite() {
            return Err("nonfinite joint probability estimate".into());
        }
        let estimate = estimate.clamp(enclosure.lower, enclosure.upper);
        Ok(Self { estimate, enclosure })
    }

    fn validate(&self) -> Result<()> {
        self.enclosure.validate()?;
        if self.enclosure.lower < 0.0 || self.enclosure.upper > 1.0
            || !self.enclosure.contains(self.estimate)
        {
            return Err("invalid joint conditional probability enclosure".into());
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct ConditionalEvent {
    pub event: Event,
    pub probability: Interval,
    /// Absolute nanoseconds. Equal endpoints are a timed atom. A continuous
    /// cell is bounded by these endpoints and does not own a boundary atom.
    pub time_support_ns: [u64; 2],
    /// Raw holding-time moment (seconds times conditional transition
    /// mass), after all marks that split the parent arrival cell.
    /// Unavailable moments are enclosed by the time support.
    pub holding_moment: Option<Interval>,
    /// The completed event would trigger an ordinary review in the Trader.
    pub triggers_review: bool,
    /// Whether the Core cut identifies a complete economic successor for
    /// this event. Unidentified successors retain their path mass and use a
    /// bounded tail value instead of selecting a point market transition.
    pub successor_knowledge: SuccessorKnowledge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SuccessorKnowledge {
    Identified,
    /// All changes are specified, but their mass is supplied as an enclosure.
    Bounded,
    Unidentified(PublicSuccessorSupport),
}

impl From<Event> for ConditionalEvent {
    fn from(event: Event) -> Self {
        Self {
            probability: Interval::point(event.mass),
            time_support_ns: [event.time; 2],
            holding_moment: None,
            event,
            triggers_review: false,
            successor_knowledge: SuccessorKnowledge::Identified,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReviewBoundary {
    Review { scheduled_ns: u64 },
    WorkSettlement { cutoff_ns: u64 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StopReason {
    Review,
    WorkSettled,
    RunningTail,
    /// The solver stopped before reading this state. Its probability and
    /// every remaining economic contribution are bounded by
    /// `PathEconomics::unresolved_tail`.
    BudgetTail,
    /// The event probability is known or bounded, while its joint successor
    /// is not identified by the Core cut.
    UnidentifiedSupport {
        incoming_ns: [u64; 2],
        public: PublicSuccessorSupport,
    },
    OperatingEnd,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stopping {
    operating_end_ns: u64,
    boundary: ReviewBoundary,
}

impl Stopping {
    fn horizon(self) -> u64 {
        self.operating_end_ns.min(match self.boundary {
            ReviewBoundary::Review { scheduled_ns } => scheduled_ns,
            ReviewBoundary::WorkSettlement { cutoff_ns } => cutoff_ns,
        })
    }

    fn unresolved(self, reason: StopReason, support_ns: [u64; 2]) -> Option<UnresolvedPath> {
        let (incoming_ns, public_time_ns) = match reason {
            StopReason::BudgetTail => (support_ns, None),
            StopReason::UnidentifiedSupport { incoming_ns, .. } => {
                (incoming_ns, Some(support_ns))
            }
            _ => return None,
        };
        Some(UnresolvedPath {
            reason,
            incoming_ns,
            public_time_ns,
            boundary: self.boundary,
            operating_end_ns: self.operating_end_ns,
        })
    }

    fn at(self, state: &State, timed_atom: bool, triggers_review: bool, settled_work: bool) -> Option<StopReason> {
        if timed_atom && state.time == self.operating_end_ns {
            return Some(StopReason::OperatingEnd);
        }
        match self.boundary {
            ReviewBoundary::Review { scheduled_ns } if (timed_atom && state.time == scheduled_ns)
                || triggers_review => Some(StopReason::Review),
            ReviewBoundary::WorkSettlement { .. } if settled_work => {
                Some(StopReason::WorkSettled)
            }
            // The empty reference still needs a real next review.
            ReviewBoundary::WorkSettlement { .. } if state.settled() && triggers_review => {
                Some(StopReason::Review)
            }
            ReviewBoundary::WorkSettlement { cutoff_ns } if timed_atom && state.time == cutoff_ns => {
                Some(StopReason::RunningTail)
            }
            _ => None,
        }
    }
}

/// A single horizon retains residual order and command obligations. Scalar
/// inventory reads are valid only when the other continuation coordinates
/// coincide; callers needing those coordinates can read the states instead.
pub(crate) struct TerminalLaw {
    stopping: Stopping,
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
    /// Probability mass whose successors are unresolved because the solver's
    /// work/publication budget ended, the Core cut did not identify the
    /// joint event outcome. Its path
    /// value remains in `economics` as an interval and its continuation mass
    /// remains in `economic_masses` under the corresponding stop reason.
    pub unresolved_probability: Interval,
    economics: Option<ValueVector>,
    economic_masses: BTreeMap<(State, StopReason, [u64; 2]), Interval>,
    fill_price_residual: [f64; 2],
}

/// Conditional facts needed to price the same paths as the stopping law.
pub(crate) struct PathEconomics<'a> {
    pub contract: &'a Contract,
    pub maker_fee: &'a MakerFee,
    pub fill_price_residual: &'a super::model::FillPriceResidualLaw,
    pub requests_at_cut: u32,
    pub official_mark: &'a dyn Fn(usize) -> Result<OfficialMark>,
    /// Conditional interval per unit unresolved probability for path
    /// economics after the current state through the stopping boundary. It
    /// must enclose every admissible Mark, fill, Funding, fee, risk,
    /// capital-time and request contribution on the actual Core cut's
    /// supports. It excludes continuation after that boundary, which the
    /// `TerminalLaw` evaluator reads separately. Returning a point value is
    /// valid only when those supports identify it.
    pub unresolved_tail: &'a dyn Fn(&State, UnresolvedPath) -> Result<TailEconomics>,
}

#[derive(Clone, Copy)]
pub(crate) struct UnresolvedPath {
    pub reason: StopReason,
    /// Time support of the last read state.
    pub incoming_ns: [u64; 2],
    /// Time of the public partition cell, when one was read.
    pub public_time_ns: Option<[u64; 2]>,
    pub boundary: ReviewBoundary,
    pub operating_end_ns: u64,
}

impl UnresolvedPath {
    pub(crate) fn replacement_excluded(self, side: usize) -> bool {
        self.replacement_receipt_by_ns(side).is_some()
    }

    pub(crate) fn replacement_receipt_by_ns(self, side: usize) -> Option<u64> {
        match self.reason {
            StopReason::UnidentifiedSupport { public, .. } => public.replacement_receipt_by_ns[side],
            _ => None,
        }
    }

    pub(crate) fn remaining_fill_capacity(self, state: &State, side: usize) -> Result<u64> {
        let active = if self.replacement_excluded(side) {
            state.orders[side].map_or(0, |order| order.remaining)
        } else {
            state.active_fill_capacity(side)?
        };
        let waiting = self.retained_deferred(state)[side].and_then(|deferred| deferred.command.replacement)
            .map_or(0, |requested| requested.lots);
        active.checked_add(waiting).ok_or_else(|| "joint deferred fill support overflow".into())
    }

    /// The branch has a proved route back to the empty reference: every
    /// live intent is excluded from resting and all dependent intents
    /// have been removed. The receipt clocks bound that stopping time.
    pub(crate) fn certified_work_settlement(self, state: &State) -> Option<[u64; 2]> {
        let ReviewBoundary::WorkSettlement { cutoff_ns } = self.boundary else {
            return None;
        };
        if state.orders != [None; 2]
            || self.retained_deferred(state) != [None; 2]
        {
            return None;
        }
        let mut last_receipt = None;
        for side in 0..2 {
            if state.pending[side].is_some() {
                let receipt = self.replacement_receipt_by_ns(side)?;
                last_receipt = Some(last_receipt.map_or(receipt, |last: u64| last.max(receipt)));
            }
        }
        let last = last_receipt?;
        (self.incoming_ns[0] <= last && last <= cutoff_ns.min(self.operating_end_ns))
            .then_some([self.incoming_ns[0], last])
    }

    fn continuation_remaining(self, state: &State, deadline: u64) -> [u64; 2] {
        let boundary = self.operating_end_ns - deadline;
        self.certified_work_settlement(state).map_or([boundary; 2], |[first, last]| {
            [self.operating_end_ns - last, self.operating_end_ns - first]
        })
    }

    pub(crate) fn retained_deferred(self, state: &State) -> [Option<DeferredCommand>; 2] {
        let StopReason::UnidentifiedSupport { public, .. } = self.reason else {
            return state.deferred;
        };
        let mut constrained = *state;
        for predecessor in public.rejected_predecessors.into_iter().flatten() {
            constrained.resolve_dependencies(predecessor, false);
        }
        constrained.deferred
    }
}

pub(crate) struct TailEconomics {
    pub value: ValueVector,
    /// Upper bound through the stopping boundary on the same support.
    pub max_legal_capital_atoms: i128,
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

    fn hold(&self, state: &State, margin_mark: i64, seconds: Interval) -> Result<ValueVector> {
        // The command has already committed local capacity while its venue
        // outcome is unresolved. Use the same max(old, requested) exposure
        // as the hard-responsibility path until the effect or rejection is
        // observed, then value the resulting order state directly.
        let capital = self.capital_atoms(state, margin_mark, true)?;
        let mut value = ValueVector::zero();
        value.resources[CAPITAL_SECONDS] = Interval::from_integer(capital)
            .div_positive(self.money_units()?)?.mul(seconds)?;
        Ok(value)
    }

    fn capital_atoms(&self, state: &State, margin_mark: i64, include_pending: bool) -> Result<i128> {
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
            let pending = state.pending[side].filter(|_| {
                include_pending && state.awaiting_receipt[side].is_none()
            });
            let required = match pending {
                Some(PendingCommand { kind: CommandKind::Post | CommandKind::Amend { .. }, replacement, .. }) => {
                    let requested = replacement.ok_or("joint pending command lost its replacement intent")?;
                    working.max(margin(requested.price_ticks, requested.lots)?)
                }
                _ => working,
            };
            capital = capital.checked_add(required).ok_or("joint capital overflow")?;
        }
        Ok(capital)
    }

    fn record_capital(
        &self,
        maximum: &mut Option<i128>,
        state: &State,
        exact_mark: i128,
    ) -> Result<()> {
        let floor = exact_mark.div_euclid(Self::MARK_SCALE);
        let rounded = floor + i128::from(exact_mark.rem_euclid(Self::MARK_SCALE) != 0);
        let margin_mark = i64::try_from(rounded).map_err(|_| "joint capital Mark overflow")?;
        let capital = self.capital_atoms(state, margin_mark, true)?;
        *maximum = Some(maximum.map_or(capital, |before| before.max(capital)));
        Ok(())
    }

    fn tail_value(
        &self,
        maximum: &mut Option<i128>,
        state: &State,
        path: UnresolvedPath,
    ) -> Result<ValueVector> {
        let tail = (self.unresolved_tail)(state, path)?;
        tail.value.validate()?;
        if tail.max_legal_capital_atoms < 0 {
            return Err("negative joint tail capital bound".into());
        }
        *maximum = Some(maximum.map_or(tail.max_legal_capital_atoms, |before| {
            before.max(tail.max_legal_capital_atoms)
        }));
        Ok(tail.value)
    }

    fn price_tail(
        &self,
        total: &mut ValueVector,
        maximum: &mut Option<i128>,
        state: &State,
        path: UnresolvedPath,
        mass: Interval,
    ) -> Result<()> {
        *total = total.add(&self.tail_value(maximum, state, path)?.scale(mass)?)?;
        Ok(())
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
        self.funding_cash_support(inventory, rate, mark_exact_atoms)
    }

    fn funding_cash_support(&self, inventory: i64, rate: Interval, mark_exact_atoms: i128) -> Result<Interval> {
        rate.validate()?;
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
        let residual = self.fill_price_residual.of_side(side);
        let residual_value = self.notional(self.contract.units().tick, fill.lots)?
            .scale(residual)?;
        let cash = execution_cash(
            self.mark_value(edge, fill.lots)?.add(residual_value)?,
            side,
            fee,
        )?;
        value.profit = value.profit.add(cash)?;
        value.maker_notional = value.maker_notional.add(notional)?;
        Ok(())
    }
}

pub(super) fn reachable_capital_atoms(
    contract: &Contract,
    state: &State,
    margin_mark: i64,
) -> Result<i128> {
    let held = i64::try_from(
        i128::from(state.inventory.unsigned_abs()) * i128::from(contract.units().lot),
    ).map_err(|_| "joint inventory quantity overflow")?;
    let position = if state.inventory < 0 { -held } else { held };
    let mut capital = contract.position_margin_at_mark(position, margin_mark)?;
    for (side, order) in state.orders.iter().enumerate() {
        let signed_side = if side == 0 { 1 } else { -1 };
        let margin = |ticks: i64, lots: u64| -> Result<i128> {
            let price = ticks.checked_mul(contract.units().tick)
                .ok_or("joint order price overflow")?;
            let quantity = i64::try_from(
                i128::from(lots) * i128::from(contract.units().lot),
            ).map_err(|_| "joint order quantity overflow")?;
            contract.opening_order_margin(position, signed_side, quantity, price)
        };
        let working = order.map_or(Ok(0), |order| margin(order.price_ticks, order.remaining))?;
        let pending = state.pending[side].filter(|_| state.awaiting_receipt[side].is_none());
        let required = match pending {
            Some(PendingCommand { kind: CommandKind::Post | CommandKind::Amend { .. }, replacement, .. }) => {
                let requested = replacement.ok_or("joint pending command lost its replacement intent")?;
                working.max(margin(requested.price_ticks, requested.lots)?)
            }
            _ => working,
        };
        capital = capital.checked_add(required).ok_or("joint capital overflow")?;
    }
    Ok(capital)
}

impl TerminalLaw {
    /// Keep a quantity-independent opening partition for fresh Posts.
    /// The unread suffix supports depend on receipt deadlines, while the
    /// public arrival only bounds when the unread branch started. Widen
    /// the public cell to the full suffix and combine its mass with other
    /// cells that have the same retained obligations. The individual law
    /// is still used for the first candidate and any identified successor.
    pub(super) fn compact_open_post_cells(
        &self,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        let Some((opening_ns, market, inventory)) = self.opening else {
            return Ok(None);
        };
        let is_fresh = |state: &State, incoming_ns, public: &PublicSuccessorSupport| {
            incoming_ns == [opening_ns; 2] && !public.resource_limited
                && public.rejected_predecessors == [None; 2]
                && state.market == market && state.inventory == inventory
                && state.orders == [None; 2] && state.deferred == [None; 2]
                && state.awaiting_receipt == [None; 2] && state.fills == [0; 2]
                && state.last_funding_ns.is_none()
                && state.pending.iter().any(Option::is_some)
                && state.pending.iter().flatten().all(|command| {
                    command.kind == CommandKind::Post && command.replacement.is_some()
                })
        };
        if self.economic_masses.is_empty() || !self.economic_masses.keys().all(|(state, reason, _)| {
            matches!(reason, StopReason::UnidentifiedSupport { incoming_ns, public }
                if is_fresh(state, *incoming_ns, public))
        }) {
            return Ok(None);
        }
        work.charge(self.economic_masses.len())?;
        let mut masses = BTreeMap::<_, Interval>::new();
        let time = [opening_ns, self.stopping.horizon()];
        for (&(mut state, reason, _), &mass) in &self.economic_masses {
            let StopReason::UnidentifiedSupport { incoming_ns, public } = reason else {
                return Err("fresh Post partition lost its unread support".into());
            };
            // Both the payoff and forecasts are now evaluated on this
            // widened public support. No event-specific FIFO or Mark
            // constraint is carried across different public cells.
            state.time = time[1];
            let reason = StopReason::UnidentifiedSupport {
                incoming_ns,
                public: PublicSuccessorSupport {
                    source: RowSource::Unresolved,
                    trade: None,
                    depth_history_matches_cut: false,
                    mark_history_matches_cut: false,
                    replacement_receipt_by_ns: public.replacement_receipt_by_ns,
                    rejected_predecessors: [None; 2],
                    resource_limited: false,
                },
            };
            let key = (state, reason, time);
            if let Some(held) = masses.get_mut(&key) {
                *held = held.add(mass)?.probability()?;
            } else {
                reserve_solver_items::<((State, StopReason, [u64; 2]), Interval)>(work, 1)?;
                masses.insert(key, mass);
            }
        }
        Ok(Some(Self {
            stopping: self.stopping,
            opening: self.opening,
            states: BTreeMap::new(),
            period_reward: 0.0,
            risk: super::super::reward::PathRiskMoments::ZERO,
            max_legal_capital_atoms: None,
            unresolved_probability: self.unresolved_probability,
            economics: None,
            economic_masses: masses,
            fill_price_residual: self.fill_price_residual,
        }))
    }

    /// The Core currently publishes quantity-independent opening cells for
    /// fresh Posts. Reuse those cells only while no private event has
    /// changed the opening inventory, generations, or stop. Rescore the
    /// unread suffix with the new quantity, including its capital and
    /// terminal responsibility.
    pub(super) fn reprice_open_posts(
        &self,
        prices: [Option<i64>; 2],
        quantities: [u64; 2],
        mut tail: impl FnMut(&State, UnresolvedPath) -> Result<TailEconomics>,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        let Some((opening_ns, market, inventory)) = self.opening else {
            return Ok(None);
        };
        let requests = prices.iter().flatten().count() as u32;
        if self.economic_masses.is_empty() || requests == 0
            || (0..2).any(|side| prices[side].is_some() != (quantities[side] > 0))
            || !self.economic_masses.keys().all(|(state, reason, _)| {
                state.market == market && state.inventory == inventory
                    && state.orders == [None; 2] && state.deferred == [None; 2]
                    && state.awaiting_receipt == [None; 2] && state.fills == [0; 2]
                    && state.last_funding_ns.is_none()
                    && (0..2).all(|side| match (state.pending[side], prices[side]) {
                        (None, None) => true,
                        (Some(command), Some(price)) => command.kind == CommandKind::Post
                            && command.replacement.is_some_and(|order| order.price_ticks == price),
                        _ => false,
                    })
                    && matches!(reason, StopReason::UnidentifiedSupport { incoming_ns, public }
                        if *incoming_ns == [opening_ns; 2] && !public.resource_limited)
            })
        {
            return Ok(None);
        }
        reserve_tail_mixture(self.economic_masses.len(), work)?;
        reserve_solver_items::<((State, StopReason, [u64; 2]), Interval)>(
            work, self.economic_masses.len(),
        )?;
        let mut economics = ValueVector::zero();
        economics.resources[REQUESTS] = Interval::point(f64::from(requests));
        let mut masses = BTreeMap::new();
        let mut maximum = None;
        let mut tails = Vec::with_capacity(self.economic_masses.len());
        for (&(mut state, reason, time), &mass) in &self.economic_masses {
            for (side, command) in state.pending.iter_mut().enumerate() {
                if let Some(command) = command {
                    command.replacement.as_mut().ok_or("shared Post cell lost its replacement")?
                        .lots = quantities[side];
                }
            }
            let path = self.stopping.unresolved(reason, time)
                .ok_or("shared Post cell lost its unread suffix")?;
            let value = tail(&state, path)?;
            if value.max_legal_capital_atoms < 0 {
                return Err("negative joint tail capital bound".into());
            }
            tails.push((mass, value.value));
            maximum = Some(maximum.map_or(value.max_legal_capital_atoms, |held: i128| {
                held.max(value.max_legal_capital_atoms)
            }));
            masses.insert((state, reason, time), mass);
        }
        economics = economics.add(&conditional_tail_value(&tails, &mut MixtureScratch::default())?)?;
        Ok(Some(Self {
            stopping: self.stopping,
            opening: self.opening,
            states: BTreeMap::new(),
            period_reward: 0.0,
            risk: super::super::reward::PathRiskMoments::ZERO,
            max_legal_capital_atoms: maximum,
            unresolved_probability: self.unresolved_probability,
            economics: Some(economics),
            economic_masses: masses,
            fill_price_residual: self.fill_price_residual,
        }))
    }

    pub(super) fn with_fill_price_residual(
        mut self, law: &crate::control::model::FillPriceResidualLaw,
    ) -> Result<Self> {
        law.validate()?;
        self.fill_price_residual = law.ticks;
        Ok(self)
    }

    /// Expected time to the stop on the same probability cells as the
    /// valuation. An unread suffix may stop anywhere between its last
    /// committed state and the propagation deadline.
    pub(crate) fn economic_elapsed_seconds(&self, work: &mut dyn SolverWork) -> Result<Interval> {
        let (opening, _, _) = self.opening.ok_or("joint law has no common opening time")?;
        let horizon = self.stopping.horizon().checked_sub(opening)
            .ok_or("joint stopping horizon precedes its opening time")?;
        let seconds = |ns| Interval::from_integer(i128::from(ns))
            .div_positive(Interval::point(1_000_000_000.0));
        work.charge(self.economic_masses.len())?;
        let mut moment = Interval::point(0.0);
        for ((state, reason, support), mass) in &self.economic_masses {
            let [first, last] = self.stopping.unresolved(*reason, *support)
                .map_or(*support, |path| path.certified_work_settlement(state)
                    .unwrap_or([path.incoming_ns[0], self.stopping.horizon()]));
            let holding = seconds(first.checked_sub(opening)
                .ok_or("joint stop precedes its opening time")?)?
                .hull(seconds(last.checked_sub(opening)
                    .ok_or("joint stop precedes its opening time")?)?);
            moment = moment.add(holding.mul(*mass)?)?;
        }
        moment.clamp(0.0, seconds(horizon)?.upper)
    }

    /// Enclose one side's fill moments on the same stopping masses used by
    /// the economic valuation. Unidentified and budget-limited paths retain
    /// all fills their outstanding order and command support can produce.
    pub(crate) fn economic_fill_moments(
        &self,
        side: usize,
        work: &mut dyn SolverWork,
    ) -> Result<FillMoments> {
        if side >= 2 || self.economics.is_none() {
            return Err("joint economic fill moments require an economic stopping law".into());
        }
        work.charge(self.economic_masses.len())?;
        let mut probability = Interval::point(0.0);
        let mut lots = Interval::point(0.0);
        let mut lots_squared = Interval::point(0.0);
        for ((state, reason, time), mass) in &self.economic_masses {
            let observed = state.fills[side];
            let mut maximum = observed;
            if let Some(path) = self.stopping.unresolved(*reason, *time) {
                maximum = maximum
                    .checked_add(path.remaining_fill_capacity(state, side)?)
                    .ok_or("joint fill forecast support overflow")?;
            }
            if observed > 0 {
                probability = probability.add(*mass)?;
            } else if maximum > 0 {
                probability = probability.add(Interval::new(0.0, mass.upper)?)?;
            }
            let fill_support = Interval::new(
                Interval::from_integer(i128::from(observed)).lower,
                Interval::from_integer(i128::from(maximum)).upper,
            )?;
            lots = lots.add(mass.mul(fill_support)?)?;
            lots_squared = lots_squared.add(mass.mul(fill_support.square()?)?)?;
        }
        Ok(FillMoments {
            probability: probability.probability()?,
            lots: lots.max(Interval::point(0.0)),
            lots_squared: lots_squared.max(Interval::point(0.0)),
        })
    }

    /// Score the economic step once and read continuation on the entire
    /// remaining-time support of each stop, in nanoseconds. For `BudgetTail`
    /// and `UnidentifiedSupport`, `PathEconomics::unresolved_tail` already
    /// encloses path contributions through the stopping boundary.
    /// `unresolved_continuation` receives the remaining-time support at
    /// the tail's stop. It must enclose only continuation after that stop
    /// over every reachable successor. The ordinary callback is used for
    /// identified stopping states. The successor state's time is the
    /// representative coordinate, not a point law.
    pub(crate) fn economic_value(
        &self,
        constraints: &OperatingConstraints,
        mut continuation: impl FnMut(&State, StopReason, [u64; 2], &mut dyn SolverWork) -> Result<Interval>,
        mut unresolved_continuation: impl FnMut(&State, UnresolvedPath, [u64; 2], &mut dyn SolverWork) -> Result<Interval>,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        let value = constraints.score(self.economics.as_ref()
            .ok_or("joint stopping law has no economic accounting")?)?;
        let count = self.economic_masses.len();
        work.charge(count.saturating_mul(count.max(1).ilog2() as usize + 1).saturating_mul(2))?;
        reserve_solver_buffers(work, &[
            (count, std::mem::size_of::<(Interval, Interval)>()),
            (count, std::mem::size_of::<(Interval, f64)>()),
            (count, std::mem::size_of::<f64>()),
        ])?;
        let mut continuations = Vec::with_capacity(count);
        for ((state, reason, [first, last]), mass) in &self.economic_masses {
            let end = self.stopping.operating_end_ns;
            let remaining = [end - last, end - first];
            let next = if let Some(path) = self.stopping.unresolved(*reason, [*first, *last]) {
                unresolved_continuation(
                    state, path, path.continuation_remaining(state, self.stopping.horizon()), work,
                )?
            } else {
                continuation(state, *reason, remaining, work)?
            };
            continuations.push((*mass, next));
        }
        value.add(MixtureScratch::default().interval(continuations.into_iter())?)
    }

    /// Compare laws from the same cut and frozen model, with shared market
    /// IDs and continuation coordinates. The caller must use the same
    /// market-ID mapping, economics, constraints, and continuation functions
    /// for both laws. `unresolved_continuation` receives the remaining-time
    /// support at the tail's stop and must enclose value after that stop
    /// across every reachable successor. Bound the unmatched
    /// continuation against its signed mass and retain the within-cell value
    /// spread on overlapping mass. Both state continuations are relative
    /// to the opening inventory's reference at their own remaining time.
    /// Restore that reference's time difference to one exact time shared
    /// by both laws before applying the signed masses.
    pub(crate) fn economic_difference(
        &self,
        reference: &Self,
        constraints: &OperatingConstraints,
        mut continuation: impl FnMut(&State, StopReason, [u64; 2], &mut dyn SolverWork) -> Result<Interval>,
        mut unresolved_continuation: impl FnMut(&State, UnresolvedPath, [u64; 2], &mut dyn SolverWork) -> Result<Interval>,
        mut reference_time_difference: impl FnMut([u64; 2], u64, &mut dyn SolverWork) -> Result<Interval>,
        work: &mut dyn SolverWork,
    ) -> Result<Interval> {
        if self.stopping != reference.stopping
            || self.opening.is_none()
            || self.opening != reference.opening
        {
            return Err("joint action comparison requires a common market cut and deadline".into());
        }
        let missing = || "joint stopping law has no economic accounting";
        let reward = self.economics.as_ref().ok_or_else(missing)?
            .sub(reference.economics.as_ref().ok_or_else(missing)?)?;
        let immediate = constraints.score(&reward)?;
        let mut candidate = self.economic_masses.iter().peekable();
        let mut baseline = reference.economic_masses.iter().peekable();
        let zero = Interval::point(0.0);
        let mut signed_value = zero;
        let mut within_cell_error = zero;
        let mut time_anchor = None;
        let mut value_center = None;
        let mut support: Option<Interval> = None;
        let mut positive_mass = zero;
        let mut negative_mass = zero;
        loop {
            let (&(state, reason, [first, last]), positive, negative) = match (candidate.peek(), baseline.peek()) {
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
            let overlap = positive.upper.min(negative.upper);
            if mass == zero && overlap == 0.0 {
                continue;
            }
            let end = self.stopping.operating_end_ns;
            let (relative, remaining) = if let Some(path) = self.stopping.unresolved(reason, [first, last]) {
                // Continue at the bounded stop when all receipts resolve
                // the work. Other unread paths accrue to their boundary.
                let remaining = path.continuation_remaining(&state, self.stopping.horizon());
                (unresolved_continuation(&state, path, remaining, work)?, remaining)
            } else {
                let remaining = [end - last, end - first];
                (continuation(&state, reason, remaining, work)?, remaining)
            };
            // Use one time from the first contributing cell for both laws.
            // Exact common stops can then cancel the reference directly.
            let anchor = *time_anchor.get_or_insert(remaining[0]);
            let next = relative.add(reference_time_difference(remaining, anchor, work)?)?;
            next.validate()?;
            // The two laws may place their shared mass at different times
            // within this cell. Its continuation difference is bounded by
            // that mass times the cell's value span, even at equal mass.
            if overlap > 0.0 && next.lower < next.upper {
                let span = Interval::point(next.upper).sub(Interval::point(next.lower))?;
                within_cell_error = within_cell_error.add(span.scale(overlap)?)?;
            }
            if mass != zero {
                // Both stopping laws have exact total mass one. Subtract
                // a common scalar from every continuation before applying
                // signed mass bounds. The level itself creates no error.
                let center = *value_center.get_or_insert(Interval::point(next.midpoint()));
                signed_value = signed_value.add(next.sub(center)?.mul(mass)?)?;
                support = Some(support.map_or(next, |held| held.hull(next)));
                positive_mass = positive_mass.add(Interval::point(mass.upper.max(0.0)))?;
                negative_mass = negative_mass.add(Interval::point((-mass.lower).max(0.0)))?;
            }
        }
        if let Some(support) = support {
            // Zero net mass makes both signs move the same total mass.
            // The continuation spread bounds the value of each unmatched unit.
            let span = Interval::point(support.upper).sub(Interval::point(support.lower))?;
            let spread = span.scale(positive_mass.upper.min(negative_mass.upper).min(1.0))?.upper;
            signed_value = signed_value.clamp(-spread, spread)?;
        }
        let error = within_cell_error.upper;
        immediate.add(signed_value)?.add(Interval::new(-error, error)?)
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
                    (s.time, s.market, s.orders, s.pending, s.deferred, s.awaiting_receipt, s.last_funding_ns)
                        != (
                            first.time,
                            first.market,
                            first.orders,
                            first.pending,
                            first.deferred,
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
        [(start, 1.0, None)],
        Stopping {
            operating_end_ns: horizon,
            boundary: ReviewBoundary::Review { scheduled_ns: horizon },
        },
        |state, _, _| Ok(events(state)?.into_iter().map(ConditionalEvent::from).collect()),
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
    mut events: impl FnMut(&State, &mut dyn SolverWork) -> Result<Vec<Event>>,
    reward: impl FnMut(&State, &Event, &State, &[Fill]) -> Result<f64>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    propagate_until(
        initial.into_iter().map(|(state, mass)| (state, mass, None)),
        Stopping {
            operating_end_ns: horizon,
            boundary: ReviewBoundary::WorkSettlement { cutoff_ns: horizon },
        },
        |state, _, work| Ok(events(state, work)?.into_iter().map(ConditionalEvent::from).collect()),
        reward,
        None,
        work,
    )
}

/// The producer must partition one normalized conditional measure at each
/// state, including survival to the next boundary or atom. Its enclosures
/// must cover integration/rounding error for each partition cell. A cell's
/// transition and raw duration moment must be valid for any incoming mixture
/// on its time support and market state. This makes incoming mass addition
/// valid without identifying the within-cell arrival distribution. Fully
/// identified cells supply exact marks and changes in evidenced order. A cell
/// whose joint successor is not identified must be explicitly marked
/// `Unidentified` with no point changes, so its whole path is valued by the
/// economic tail envelope. The producer must bound any market-state
/// compression or retain the full conditioning state.
pub(crate) fn economic_review_from(
    initial: impl IntoIterator<Item = (State, ConditionalMass)>,
    operating_end_ns: u64,
    boundary: ReviewBoundary,
    mut events: impl FnMut(&State, [u64; 2], u64, &mut dyn SolverWork) -> Result<Vec<ConditionalEvent>>,
    economics: &PathEconomics<'_>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    let stopping = Stopping { operating_end_ns, boundary };
    let boundary_limit_ns = stopping.horizon();
    let mut suffix = Vec::new();
    propagate_until(
        initial.into_iter().map(|(state, mass)| (state, mass.estimate, Some(mass.enclosure))),
        stopping,
        |state, time_support, work| {
            let mut rows = events(state, time_support, boundary_limit_ns, work)?;
            // Disjoint, exhaustive cells of one measure share unit mass.
            // Sum the other cells directly to retain small tail bounds.
            work.charge(rows.len().saturating_mul(2))?;
            suffix.clear();
            if rows.len() > suffix.capacity() {
                reserve_solver_items::<Interval>(work, rows.len())?;
                suffix.reserve_exact(rows.len());
            }
            let one = Interval::point(1.0);
            let zero = Interval::point(0.0);
            let mut remaining = zero;
            for row in rows.iter().rev() {
                match row.successor_knowledge {
                    SuccessorKnowledge::Identified => ConditionalMass {
                        estimate: row.event.mass,
                        enclosure: row.probability,
                    }.validate()?,
                    SuccessorKnowledge::Bounded | SuccessorKnowledge::Unidentified(_) => {
                        if row.probability.probability()? != row.probability {
                            return Err("invalid joint event probability enclosure".into());
                        }
                    }
                }
                suffix.push(remaining);
                remaining = remaining.add(row.probability)?;
            }
            if !remaining.contains(1.0) {
                return Err("joint economic event masses do not enclose unit mass".into());
            }
            let mut prefix = zero;
            for (row, after) in rows.iter_mut().zip(suffix.iter().rev()) {
                let complement = one.sub(prefix.add(*after)?)?;
                prefix = prefix.add(row.probability)?;
                row.probability = row.probability.clamp(complement.lower, complement.upper)?;
                if row.successor_knowledge == SuccessorKnowledge::Identified {
                    row.event.mass = row.event.mass.clamp(row.probability.lower, row.probability.upper);
                }
            }
            Ok(rows)
        },
        |_, _, _, _| Ok(0.0),
        Some(economics),
        work,
    )
}

type FrontierKey = (u64, u64, usize, State, Option<StopReason>);
type PathMass = (f64, Option<Interval>);

/// Retain every state that has not yet been expanded after a resource stop.
/// The tail callback supplies a value enclosure for the unobserved suffix.
/// No probability is discarded or renormalized.
fn retain_unread_tail(
    frontier: &mut BTreeMap<FrontierKey, PathMass>,
    current: Option<(FrontierKey, PathMass)>,
    economics: &PathEconomics<'_>,
    terminal: &mut BTreeMap<State, f64>,
    economic_masses: &mut BTreeMap<(State, StopReason, [u64; 2]), Interval>,
    economic_value: &mut Option<ValueVector>,
    unresolved_probability: &mut Interval,
    max_legal_capital_atoms: &mut Option<i128>,
    stopping: Stopping,
    work: &mut dyn SolverWork,
) -> Result<()> {
    if let Some((key, mass)) = current {
        frontier.insert(key, mass);
    }
    let unread = std::mem::take(frontier);
    let item_bytes = std::mem::size_of::<(State, f64)>()
        .saturating_add(std::mem::size_of::<((State, StopReason, [u64; 2]), Interval)>());
    let tail_bytes = unread.len().checked_mul(item_bytes)
        .ok_or("joint unresolved-tail allocation size overflow")?;
    // Tail publication may follow a deadline stop. Admit the memory needed
    // to retain probability and terminal-state records without rechecking the
    // expired compute deadline.
    work.reserve_memory(tail_bytes)?;
    for ((last, first, _, state, reason), (estimate, bound)) in unread {
        let bound = bound.ok_or("economic work tail has no probability enclosure")?
            .probability()?;
        if bound.upper == 0.0 {
            continue;
        }
        let needs_unresolved_path = reason.is_none() || reason == Some(StopReason::BudgetTail);
        let reason = reason.unwrap_or(StopReason::BudgetTail);
        if needs_unresolved_path {
            let path = stopping.unresolved(reason, [first, last])
                .ok_or("unread joint path has no budget stop")?;
            let total = economic_value.as_mut()
                .ok_or("economic work tail has no value accumulator")?;
            economics.price_tail(total, max_legal_capital_atoms, &state, path, bound)?;
            *unresolved_probability = unresolved_probability.add(bound)?.probability()?;
        }
        let terminal_mass = terminal.entry(state).or_default();
        *terminal_mass += estimate;
        if !terminal_mass.is_finite() {
            return Err("joint unresolved terminal estimate overflow".into());
        }
        let held = economic_masses
            .entry((state, reason, [first, last]))
            .or_insert(Interval::point(0.0));
        *held = held.add(bound)?.probability()?;
    }
    Ok(())
}

fn reserve_tail_mixture(count: usize, work: &mut dyn SolverWork) -> Result<()> {
    let order = count.max(1).ilog2() as usize + 1;
    work.charge(count.saturating_mul(order).saturating_mul(10))?;
    reserve_solver_buffers(work, &[
        (count, std::mem::size_of::<(Interval, ValueVector)>()),
        (count, std::mem::size_of::<(Interval, f64)>()),
        (count, std::mem::size_of::<f64>()),
    ])
}

fn conditional_tail_value(
    branches: &[(Interval, ValueVector)],
    scratch: &mut MixtureScratch,
) -> Result<ValueVector> {
    ValueVector::conditional_mixture_with(
        branches.iter().map(|(mass, value)| (*mass, value)), scratch,
    )
}

fn propagate_until(
    initial: impl IntoIterator<Item = (State, f64, Option<Interval>)>,
    stopping: Stopping,
    mut events: impl FnMut(&State, [u64; 2], &mut dyn SolverWork) -> Result<Vec<ConditionalEvent>>,
    mut reward: impl FnMut(&State, &Event, &State, &[Fill]) -> Result<f64>,
    economics: Option<&PathEconomics<'_>>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    let horizon = stopping.horizon();
    // Chronological by cell. Successive events within a single cell
    // use successive layers; all predecessors of a layer are processed
    // before moving on. This keeps the actual duration continuous even
    // when two events share one nanosecond panel.
    let mut frontier = BTreeMap::<FrontierKey, PathMass>::new();
    let add_mass = |held: &mut (f64, Option<Interval>), point, bound: Option<Interval>| -> Result<()> {
        held.0 += point;
        if let Some(bound) = bound {
            held.1 = Some(held.1.unwrap_or(Interval::point(0.0)).add(bound)?);
        }
        Ok(())
    };
    let (mut count, mut initial_mass) = (0usize, 0.0);
    let mut initial_mass_enclosure = Interval::point(0.0);
    let mut initial_time = None;
    let mut common_market = None;
    let mut mixed_markets = false;
    let mut initial_inventory = None;
    let initial = initial.into_iter().collect::<Vec<_>>();
    for &(state, mass, enclosure) in &initial {
        if state.time > horizon
            || *initial_time.get_or_insert(state.time) != state.time
            || *initial_inventory.get_or_insert(state.inventory) != state.inventory
            || state.fills != [0; 2]
            || !(0.0..=1.0).contains(&mass)
            || (0..2).any(|side| {
                let receipt = state.awaiting_receipt[side];
                let deferred = state.deferred[side];
                let invalid_waiting = deferred.is_some_and(|waiting| {
                    waiting.command.id == 0
                        || !waiting.command.has_valid_intent()
                        || state.pending.iter().flatten().any(|sent| sent.id == waiting.command.id)
                        || waiting.after_ack.iter().copied().filter(|&id| id != 0).any(|id| {
                            id == waiting.command.id
                                || !(state.pending.iter().flatten().any(|sent| sent.id == id)
                                    || state.deferred.iter().flatten().any(|prior| prior.command.id == id))
                        })
                });
                invalid_waiting || receipt.is_some_and(|receipt| {
                    let [first, last] = receipt.outcome_support_ns;
                    first > last || last > state.time || state.pending[side].is_none()
                }) || state.pending[side].is_some_and(|pending| {
                    pending.id == 0
                        || (economics.is_some() && !pending.has_valid_intent()
                            && !receipt.is_some_and(|receipt| receipt.outcome == CommandOutcome::Installed
                                && pending.kind == CommandKind::Post
                                && pending.replacement.is_some_and(|order| order.price_ticks > 0 && order.lots == 0)))
                        || !pending.matches_observation(state.orders[side], receipt)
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
        if let Some(enclosure) = enclosure {
            ConditionalMass { estimate: mass, enclosure }.validate()?;
            initial_mass_enclosure = initial_mass_enclosure.add(enclosure)?;
        }
        if enclosure.map_or(mass, |bound| bound.upper) > 0.0 {
            mixed_markets |= *common_market.get_or_insert(state.market) != state.market;
            let reason = stopping.at(&state, true, false, false);
            if state.time == horizon && reason != Some(StopReason::OperatingEnd) {
                return Err("joint review or tail cutoff must follow the opening cut".into());
            }
        }
    }
    if economics.is_none()
        && (!initial_mass.is_finite() || (initial_mass - 1.0).abs() > 16.0 * f64::EPSILON * count as f64)
    {
        return Err("initial joint mass does not sum to one".into());
    }
    if economics.is_some() && !initial_mass_enclosure.contains(1.0) {
        return Err("joint economic initial masses do not enclose unit mass".into());
    }
    let mut terminal = BTreeMap::new();
    let mut economic_masses = BTreeMap::new();
    let mut fills = Vec::new();
    let mut tail_branches = Vec::new();
    let mut tail_scratch = MixtureScratch::default();
    let mut period_reward = 0.0;
    let mut risk = super::super::reward::PathRiskMoments::ZERO;
    let mut max_legal_capital_atoms = None;
    let mut unresolved_probability = Interval::point(0.0);
    let mut economic_value = economics.map(|economics| {
        let mut value = ValueVector::zero();
        value.resources[REQUESTS] = Interval::point(f64::from(economics.requests_at_cut));
        value
    });
    let initial_admission = work.charge(initial.len())
        .and_then(|()| reserve_solver_items::<(FrontierKey, PathMass)>(work, initial.len()));
    if let Err(error) = initial_admission {
        if economics.is_none() || !solver_resource_exhausted(&error.to_string()) {
            return Err(error);
        }
        let model = economics.expect("economic branch checked");
        let tail_bytes = initial.len().checked_mul(
            std::mem::size_of::<(State, f64)>()
                .saturating_add(std::mem::size_of::<((State, StopReason, [u64; 2]), Interval)>()),
        ).ok_or("joint initial-tail allocation size overflow")?;
        work.reserve_memory(tail_bytes)?;
        for (state, mass, bound) in initial {
            let bound = bound.ok_or("economic initial tail has no probability enclosure")?.probability()?;
            if bound.upper == 0.0 {
                continue;
            }
            let mark = (model.official_mark)(state.market)?;
            if !mark.valid() {
                return Err("invalid joint opening Official Mark".into());
            }
            model.record_capital(
                &mut max_legal_capital_atoms,
                &state,
                mark.exact_atoms()?,
            )?;
            let reason = stopping.at(&state, true, false, false).unwrap_or(StopReason::BudgetTail);
            if let Some(path) = stopping.unresolved(reason, [state.time; 2]) {
                let value = economic_value.as_mut()
                    .ok_or("economic initial tail has no value accumulator")?;
                model.price_tail(value, &mut max_legal_capital_atoms, &state, path, bound)?;
                unresolved_probability = unresolved_probability.add(bound)?.probability()?;
            }
            let terminal_mass = terminal.entry(state).or_default();
            *terminal_mass += mass;
            if !terminal_mass.is_finite() {
                return Err("joint initial-tail estimate overflow".into());
            }
            let held = economic_masses.entry((state, reason, [state.time; 2]))
                .or_insert(Interval::point(0.0));
            *held = held.add(bound)?.probability()?;
        }
        if !Interval::sum(economic_masses.values().copied())?.contains(1.0) {
            return Err("joint economic initial tail masses do not enclose unit mass".into());
        }
        return Ok(TerminalLaw {
            stopping,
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
            unresolved_probability,
            economics: economic_value,
            economic_masses,
            fill_price_residual: [0.0; 2],
        });
    }
    for (state, mass, bound) in initial {
        if bound.map_or(mass, |probability| probability.upper) == 0.0 {
            continue;
        }
        let reason = stopping.at(&state, true, false, false);
        let entry = frontier.entry((state.time, state.time, 0, state, reason));
        add_mass(entry.or_default(), mass, bound)?;
    }
    while let Some((key, path_mass)) = frontier.pop_first() {
        let ((incoming_last, incoming_first, layer, state, reason), (mass, mass_bound)) =
            (key, path_mass);
        let time_support = [incoming_first, incoming_last];
        let opening_mark = economics.map(|model| (model.official_mark)(state.market)).transpose()?;
        if opening_mark.as_ref().is_some_and(|mark| !mark.valid()) {
            return Err("invalid joint opening Official Mark".into());
        }
        let exact_mark = opening_mark.as_ref().map(OfficialMark::exact_atoms).transpose()?;
        if let (Some(model), Some(mark)) = (economics, exact_mark) {
            model.record_capital(&mut max_legal_capital_atoms, &state, mark)?;
        }
        if let Some(reason) = reason {
            if !terminal.contains_key(&state) {
                if let Err(error) = reserve_solver_items::<(State, f64)>(work, 1) {
                    if economics.is_some() && solver_resource_exhausted(&error.to_string()) {
                        retain_unread_tail(
                            &mut frontier,
                            Some((key, path_mass)),
                            economics.expect("economic branch checked"),
                            &mut terminal,
                            &mut economic_masses,
                            &mut economic_value,
                            &mut unresolved_probability,
                            &mut max_legal_capital_atoms,
                            stopping,
                            work,
                        )?;
                        break;
                    }
                    return Err(error);
                }
            }
            let mass_key = (state, reason, time_support);
            if mass_bound.is_some() && !economic_masses.contains_key(&mass_key) {
                if let Err(error) = reserve_solver_items::<((State, StopReason, [u64; 2]), Interval)>(work, 1) {
                    if economics.is_some() && solver_resource_exhausted(&error.to_string()) {
                        retain_unread_tail(
                            &mut frontier,
                            Some((key, path_mass)),
                            economics.expect("economic branch checked"),
                            &mut terminal,
                            &mut economic_masses,
                            &mut economic_value,
                            &mut unresolved_probability,
                            &mut max_legal_capital_atoms,
                            stopping,
                            work,
                        )?;
                        break;
                    }
                    return Err(error);
                }
            }
            *terminal.entry(state).or_default() += mass;
            if let Some(bound) = mass_bound {
                let held = economic_masses.entry(mass_key).or_insert(Interval::point(0.0));
                *held = held.add(bound)?.probability()?;
            }
            continue;
        }
        if let Err(error) = work.charge(1) {
            if economics.is_some() && solver_resource_exhausted(&error.to_string()) {
                retain_unread_tail(
                    &mut frontier,
                    Some((key, path_mass)),
                    economics.expect("economic branch checked"),
                    &mut terminal,
                    &mut economic_masses,
                    &mut economic_value,
                    &mut unresolved_probability,
                    &mut max_legal_capital_atoms,
                    stopping,
                    work,
                )?;
                break;
            }
            return Err(error);
        }
        let rows = match events(&state, time_support, work) {
            Ok(rows) => rows,
            Err(error) if economics.is_some() && solver_resource_exhausted(&error.to_string()) => {
                retain_unread_tail(
                    &mut frontier,
                    Some((key, path_mass)),
                    economics.expect("economic branch checked"),
                    &mut terminal,
                    &mut economic_masses,
                    &mut economic_value,
                    &mut unresolved_probability,
                    &mut max_legal_capital_atoms,
                    stopping,
                    work,
                )?;
                break;
            }
            Err(error) => return Err(error),
        };
        let has_unresolved = rows.iter().any(|row| matches!(
            row.successor_knowledge, SuccessorKnowledge::Unidentified(_)
        ) && row.probability.upper > 0.0);
        tail_branches.clear();
        let changes = rows.iter().map(|row| row.event.changes.len()).sum::<usize>();
        fills.clear();
        let preflight = work.charge(rows.len().saturating_add(changes))
            .and_then(|()| {
                if has_unresolved { reserve_tail_mixture(rows.len(), work) } else { Ok(()) }
            })
            .and_then(|()| reserve_solver_items::<(FrontierKey, PathMass)>(work, rows.len()))
            .and_then(|()| reserve_solver_items::<(State, f64)>(work, rows.len()))
            .and_then(|()| reserve_solver_items::<((State, StopReason, [u64; 2]), Interval)>(work, rows.len()))
            .and_then(|()| {
                reserve_solver_items::<Fill>(work, changes.saturating_sub(fills.capacity()))
            });
        if let Err(error) = preflight {
            if economics.is_some() && solver_resource_exhausted(&error.to_string()) {
                retain_unread_tail(
                    &mut frontier,
                    Some((key, path_mass)),
                    economics.expect("economic branch checked"),
                    &mut terminal,
                    &mut economic_masses,
                    &mut economic_value,
                    &mut unresolved_probability,
                    &mut max_legal_capital_atoms,
                    stopping,
                    work,
                )?;
                break;
            }
            return Err(error);
        }
        if fills.capacity() < changes {
            fills.try_reserve_exact(changes)
                .map_err(|_| "joint fill buffer allocation failed")?;
        }
        if has_unresolved && tail_branches.capacity() < rows.len() {
            tail_branches.try_reserve_exact(rows.len())
                .map_err(|_| "joint tail mixture allocation failed")?;
        }
        let row_count = rows.len();
        let mut total = 0.0;
        for row in rows {
            let ConditionalEvent {
                event: row,
                probability,
                time_support_ns: [first, last],
                holding_moment,
                triggers_review,
                successor_knowledge,
            } = row;
            let timed_atom = first == last;
            if !(0.0..=1.0).contains(&row.mass)
                || first < incoming_first || last < incoming_last || last > horizon
                || first > row.time || row.time > last
                || (timed_atom && incoming_first == incoming_last && last == incoming_last)
            {
                return Err("invalid joint event mass or holding time".into());
            }
            total += row.mass;
            if probability.upper == 0.0 {
                continue;
            }
            let mut next = State {
                time: last,
                market: row.market,
                ..state
            };
            fills.clear();
            let weight = mass * row.mass;
            if mass_bound.is_none() && weight == 0.0 {
                return Err("positive joint path mass underflowed".into());
            }
            let weight_bound = mass_bound
                .map(|bound| bound.mul(probability).map(|weight| {
                    weight.max(Interval::point(0.0)).min(Interval::point(1.0))
                }))
                .transpose()?;
            if let SuccessorKnowledge::Unidentified(public) = successor_knowledge {
                let malformed_resource_tail = public.resource_limited
                    && (public.source != RowSource::Unresolved
                        || probability != Interval::point(1.0)
                        || !row.changes.is_empty()
                        || [first, last] != [incoming_first, stopping.horizon()]
                        || holding_moment.is_some());
                if economics.is_none() || row.market != state.market
                    || malformed_resource_tail
                    || !row.changes.is_empty()
                {
                    return Err("unidentified joint event cannot apply private or market changes".into());
                }
                let model = economics.ok_or("unidentified joint event requires economic accounting")?;
                let bound = weight_bound.ok_or("unidentified joint event has no probability enclosure")?;
                let reason = StopReason::UnidentifiedSupport { incoming_ns: time_support, public };
                let path = stopping.unresolved(reason, [first, last])
                    .ok_or("unidentified joint path has no support")?;
                let tail = model.tail_value(&mut max_legal_capital_atoms, &state, path)?;
                tail_branches.push((probability, tail));
                unresolved_probability = unresolved_probability.add(bound)?.probability()?;
                let entry = frontier.entry((last, first, 0, next, Some(reason)));
                add_mass(entry.or_default(), 0.0, Some(bound))?;
                continue;
            }
            if has_unresolved {
                // This edge is accounted for below. The suffix mixture still
                // needs its probability as the complement of unread branches.
                tail_branches.push((probability, ValueVector::zero()));
            }
            let mut funding = 0.0;
            let mut mark = exact_mark;
            // The old inventory and working margin persist throughout the
            // cell. Integrate their lease against the raw holding-time
            // moment, rather than assigning its mean to the full weight.
            let mut edge = economics.map(|_| ValueVector::zero());
            let holding = economics.zip(opening_mark.as_ref()).map(|(model, mark)| {
                let earliest = Interval::from_integer(i128::from(first.saturating_sub(incoming_last)));
                let latest = Interval::from_integer(i128::from(last - incoming_first));
                let seconds = earliest.hull(latest)
                    .div_positive(Interval::point(1_000_000_000.0))?
                    .max(Interval::point(0.0));
                let support_moment = probability.mul(seconds)?.max(Interval::point(0.0));
                let moment = match holding_moment {
                    Some(moment) => moment.clamp(support_moment.lower, support_moment.upper)?,
                    None => support_moment,
                };
                model.hold(&state, mark.margin_atoms()?, moment)
            }).transpose()?;
            for &change in &row.changes {
                if let Change::RequestsSent { count } = change {
                    let Some(edge) = &mut edge else {
                        return Err("joint request charge requires economic accounting".into());
                    };
                    edge.resources[REQUESTS] = edge.resources[REQUESTS]
                        .add(Interval::point(f64::from(count)))?;
                    continue;
                }
                if let Change::FundingRateSupport { window_ns: [earliest_ns, latest_ns], rate, cash } = change {
                    let (Some(model), Some(edge), Some(mark)) = (economics, &mut edge, mark) else {
                        return Err("Funding rate support requires a conditional Official Mark".into());
                    };
                    if !timed_atom || latest_ns != row.time || earliest_ns > latest_ns
                        || earliest_ns <= incoming_last
                        || next.last_funding_ns.is_some_and(|booked| earliest_ns <= booked)
                        || !state.settled() || row.changes.len() != 1
                    {
                        return Err("invalid or repeated joint Funding settlement window".into());
                    }
                    edge.profit = edge.profit.add(
                        model.funding_cash_support(next.inventory, rate, mark)?.hull(cash),
                    )?;
                    next.last_funding_ns = Some(latest_ns);
                    continue;
                }
                if let Change::FundingSettlement { settlement_ns, rate_atoms, mark_exact_atoms } = change {
                    let (Some(model), Some(edge)) = (economics, &mut edge) else {
                        return Err("marked Funding settlement requires joint economic accounting".into());
                    };
                    if !timed_atom || settlement_ns != row.time || next.last_funding_ns.is_some_and(|booked| settlement_ns <= booked) {
                        return Err("invalid or repeated joint Funding settlement".into());
                    }
                    let cash = model.funding_cash(next.inventory, rate_atoms, mark_exact_atoms)?;
                    edge.profit = edge.profit.add(cash)?;
                    next.last_funding_ns = Some(settlement_ns);
                    continue;
                }
                if let Change::Funding { settlement_ns, per_long_lot } = change {
                    if !timed_atom || settlement_ns != row.time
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
                    model.record_capital(&mut max_legal_capital_atoms, &next, exact_atoms)?;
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
                let fill = next.apply([first, last], change)?;
                if matches!(change, Change::Send { .. }) && let Some(edge) = &mut edge {
                    edge.resources[REQUESTS] = edge.resources[REQUESTS].add(Interval::point(1.0))?;
                }
                if let (Some(model), Some(mark)) = (economics, mark)
                    && (fill.is_some() || matches!(change, Change::Send { .. } | Change::Apply { .. } | Change::Resolve { .. }))
                {
                    model.record_capital(&mut max_legal_capital_atoms, &next, mark)?;
                }
                if let Some(fill) = fill {
                    if let (Some(model), Some(edge), Some(mark)) = (economics, &mut edge, mark) {
                        model.fill(edge, mark, fill)?;
                        continue;
                    }
                    fills.push(fill);
                }
            }
            if let (Some(model), Some(total), Some(edge), Some(holding), Some(incoming)) =
                (economics, &mut economic_value, edge, holding, mass_bound)
            {
                if mark != Some((model.official_mark)(next.market)?.exact_atoms()?) {
                    return Err("joint Official Mark changes do not match the successor".into());
                }
                let bound = weight_bound.ok_or("joint economic path weight is missing")?;
                *total = total.add(&holding.scale(incoming)?)?.add(&edge.scale(bound)?)?;
            } else {
                period_reward += weight * (funding + reward(&state, &row, &next, &fills)?);
                if !period_reward.is_finite() {
                    return Err("invalid joint period reward".into());
                }
            }
            let reason = stopping.at(&next, timed_atom, triggers_review, !state.settled() && next.settled());
            let next_layer = if time_support == [first, last] {
                layer.checked_add(1).ok_or("joint time-cell layer overflow")?
            } else {
                0
            };
            let entry = frontier.entry((last, first, next_layer, next, reason));
            add_mass(entry.or_default(), weight, weight_bound)?;
        }
        if has_unresolved {
            let suffix = conditional_tail_value(&tail_branches, &mut tail_scratch)?;
            let incoming = mass_bound.ok_or("joint economic path weight is missing")?;
            let value = economic_value.as_mut().ok_or("joint tail has no value accumulator")?;
            *value = value.add(&suffix.scale(incoming)?)?;
        }
        if economics.is_none()
            && (!total.is_finite() || (total - 1.0).abs() > 16.0 * f64::EPSILON * row_count as f64)
        {
            return Err("joint event mass does not sum to one".into());
        }
    }
    if economics.is_some() && !Interval::sum(economic_masses.values().copied())?.contains(1.0) {
        return Err("joint economic stopping masses do not enclose unit mass".into());
    }
    Ok(TerminalLaw {
        stopping,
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
        unresolved_probability,
        economics: economic_value,
        economic_masses,
        fill_price_residual: [0.0; 2],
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
            deferred: [None; 2],
            awaiting_receipt: [None; 2],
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
        state.apply([state.time; 2], Change::Apply {
            side: 0, command: 7, effect: Effect::Replace(replacement),
        }).unwrap();
        state.apply([state.time; 2], Change::RemoveAhead { side: 0, price_ticks: 100, lots: 1 }).unwrap();
        let fill = state.apply([state.time; 2], Change::Serve { side: 0, price_ticks: 100, lots: 2 }).unwrap();
        assert!(fill.is_none());
        assert_eq!(state.orders[0], Some(replacement));
        let fill = state.apply([state.time; 2], Change::Serve { side: 0, price_ticks: 101, lots: 2 })
            .unwrap().unwrap();
        assert_eq!((fill.generation, fill.price_ticks, fill.lots), (2, 101, 1));
        assert!(state.awaiting_receipt[0].is_some());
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
        assert!(state.apply([state.time; 2], effect).is_err());
        assert_eq!(state, before);

        let mut budget = usize::MAX;
        assert!(stopped_work(state, 1, |_| unreachable!(), |_, _, _| Ok(0.0), &mut budget)
            .is_err());

        state.pending[0].as_mut().unwrap().kind = CommandKind::Amend { previous_generation: 1 };
        state.apply([state.time; 2], Change::ServeGeneration { side: 0, generation: 1, lots: 1 }).unwrap();
        let filled = state;
        assert!(state.apply([state.time; 2], effect).is_err());
        assert_eq!(state, filled);
        state.apply([state.time; 2], Change::Resolve { side: 0, command: 7, effect: Effect::Reject }).unwrap();
        assert!(state.settled());
        assert_eq!(state.inventory, 1);
    }

    #[test]
    fn applied_post_and_amend_can_resume_while_waiting_for_receipt() {
        for kind in [CommandKind::Post, CommandKind::Amend { previous_generation: 1 }] {
            let mut state = start();
            state.orders = [Some(Order { generation: 2, price_ticks: 101, ahead: 0, remaining: 1 }), None];
            state.pending[0] = Some(PendingCommand { id: 7, kind, generation: 2, replacement: None });
            state.awaiting_receipt[0] = Some(AwaitingReceipt {
                outcome: CommandOutcome::Installed,
                outcome_support_ns: [state.time; 2],
            });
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
