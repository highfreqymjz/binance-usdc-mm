//! Common-time fill law on a sparse frontier. The market node names the
//! conditional law of the next marked event, including its holding time.
use super::{PublicSuccessorSupport, Result, RowSource, SolverWork, reserve_solver_items};
use crate::contracts::Contract;
use crate::control::{
    fill::FillMoments,
    interval::Interval,
    reward::{CAPITAL_SECONDS, MixtureScratch, OperatingConstraints, REQUESTS, ValueVector},
};
use crate::facts::{MARK_EXACT_SCALE, OfficialMark, SETTLED_FUNDING_RATE_SCALE};
use crate::control::inventory::{solver_resource_exhausted, reserve_solver_buffers};
use std::collections::BTreeMap;
use std::sync::Arc;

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
    /// Send one economic command and retain its intent until the receipt.
    Send { side: usize, command: PendingCommand },
    /// Native-precision Official Mark in identified event order.
    OfficialMark { exact_atoms: i128 },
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
            Change::OfficialMark { .. }
            | Change::FundingSettlement { .. } | Change::FundingRateSupport { .. } => return Ok(None),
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
            Change::OfficialMark { .. }
            | Change::FundingSettlement { .. } | Change::FundingRateSupport { .. } => unreachable!(),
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
    /// Consecutive refinements of the same public arrival cell share its
    /// probability bound, even when depth or private marks are unidentified.
    pub public_parent: Option<(usize, Interval)>,
    /// Absolute nanoseconds. Equal endpoints are a timed atom. A continuous
    /// cell is bounded by these endpoints and does not own a boundary atom.
    pub time_support_ns: [u64; 2],
    /// Raw holding-time moment (seconds times conditional transition
    /// mass), after all marks that split the parent arrival cell.
    /// Unavailable moments are enclosed by the time support.
    pub holding_moment: Option<Interval>,
    /// The completed event would trigger an ordinary review in the Trader.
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

#[cfg(test)]
impl From<Event> for ConditionalEvent {
    fn from(event: Event) -> Self {
        Self {
            probability: Interval::point(event.mass),
            public_parent: None,
            time_support_ns: [event.time; 2],
            holding_moment: None,
            event,
            successor_knowledge: SuccessorKnowledge::Identified,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReviewBoundary {
    pub scheduled_ns: u64,
}

impl ReviewBoundary {
    pub(super) fn deadline_ns(self) -> u64 {
        self.scheduled_ns
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum StopReason {
    Review,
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
        self.operating_end_ns.min(self.boundary.deadline_ns())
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

    fn at(self, state: &State, timed_atom: bool) -> Option<StopReason> {
        if !timed_atom || state.time != self.horizon() {
            return None;
        }
        Some(if state.time == self.operating_end_ns {
            StopReason::OperatingEnd
        } else {
            StopReason::Review
        })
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
    /// Probability mass whose successors are unresolved because the solver's
    /// work/publication budget ended, the Core cut did not identify the
    /// joint event outcome. Its path
    /// value remains in `economics` as an interval and its continuation mass
    /// remains in `economic_masses` under the corresponding stop reason.
    pub unresolved_probability: Interval,
    economics: Option<ValueVector>,
    economic_masses: EconomicMasses,
}

type EconomicCell = (State, StopReason, [u64; 2]);

enum EconomicMasses {
    Materialized(BTreeMap<EconomicCell, Interval>),
    OpenPosts { partition: Arc<OpenPostPartition>, quantities: [u64; 2] },
}

struct OpenPostPartition {
    masses: BTreeMap<EconomicCell, Interval>,
    prices: [Option<i64>; 2],
    fill_tail_support: [Interval; 2],
    elapsed_seconds: Interval,
}

impl EconomicMasses {
    fn len(&self) -> usize {
        match self {
            Self::Materialized(masses) => masses.len(),
            Self::OpenPosts { partition, .. } => partition.masses.len(),
        }
    }

    fn iter(&self) -> impl Iterator<Item = (EconomicCell, Interval)> + '_ {
        let (masses, quantities) = match self {
            Self::Materialized(masses) => (masses, None),
            Self::OpenPosts { partition, quantities } => (&partition.masses, Some(*quantities)),
        };
        // On a shared partition all opening states are identical. Changing
        // their quantities together preserves the cell ordering of the merge.
        masses.iter().map(move |(&(mut state, reason, time), &mass)| {
            if let Some(quantities) = quantities {
                for (command, lots) in state.pending.iter_mut().zip(quantities) {
                    if let Some(requested) = command.as_mut().and_then(|command| command.replacement.as_mut()) {
                        requested.lots = lots;
                    }
                }
            }
            ((state, reason, time), mass)
        })
    }
}

/// Conditional facts needed to price the same paths as the stopping law.
pub(crate) struct PathEconomics<'a> {
    pub contract: &'a Contract,
    pub requests_at_cut: u32,
    pub official_mark: &'a dyn Fn(usize) -> Result<OfficialMark>,
    /// Conditional interval per unit unresolved probability for path
    /// economics after the current state through the stopping boundary. It
    /// must enclose every admissible Mark, fill, Funding, fee, risk,
    /// capital-time and request contribution on the actual Core cut's
    /// supports. It excludes continuation after that boundary, which the
    /// `TerminalLaw` evaluator reads separately. Returning a point value is
    /// valid only when those supports identify it.
    pub unresolved_tail: &'a dyn Fn(&State, UnresolvedPath) -> Result<ValueVector>,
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

    fn command_receipt(self, side: usize) -> Option<super::CommandReceipt> {
        match self.reason {
            StopReason::UnidentifiedSupport { public, .. } => public.receipts[side],
            _ => None,
        }
    }

    pub(super) fn deadline_ns(self) -> u64 {
        Stopping { operating_end_ns: self.operating_end_ns, boundary: self.boundary }.horizon()
    }

    fn receipt_by_deadline(self, side: usize) -> Option<super::CommandReceipt> {
        self.command_receipt(side).filter(|receipt| receipt.window_ns[1] <= self.deadline_ns())
    }

    pub(crate) fn replacement_receipt_by_ns(self, side: usize) -> Option<u64> {
        // A rejected, never-installed replacement cannot fill anywhere
        // on this path, even if its rejection receipt is still pending.
        self.command_receipt(side)
            .filter(|receipt| receipt.outcome != CommandOutcome::Installed)
            .map(|receipt| receipt.window_ns[1])
    }

    pub(crate) fn previous_generation_ends_by_ns(self, side: usize) -> Option<u64> {
        self.receipt_by_deadline(side)
            .filter(|receipt| receipt.outcome != CommandOutcome::Rejected)
            .map(|receipt| receipt.window_ns[1])
    }

    pub(crate) fn has_unread_command_at_boundary(self, state: &State) -> bool {
        (0..2).any(|side| {
            state.pending[side].is_some() && self.receipt_by_deadline(side).is_none()
        }) || self.retained_deferred(state).iter().any(Option::is_some)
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

    pub(crate) fn retained_deferred(self, state: &State) -> [Option<DeferredCommand>; 2] {
        let mut constrained = *state;
        for receipt in (0..2).filter_map(|side| self.command_receipt(side)) {
            if receipt.outcome == CommandOutcome::Rejected {
                constrained.resolve_dependencies(receipt.command, false);
            }
        }
        if self.deadline_ns() == self.operating_end_ns {
            // A Maker intent that still needs an ACK occurring at or after
            // the exclusive send deadline cannot become a venue order.
            // Rejecting its dependency chain here affects only the valued
            // set of possible sends. Core retains its own command state.
            for side in 0..constrained.deferred.len() {
                let Some(waiting) = constrained.deferred[side] else { continue };
                let misses_send_window = waiting.command.kind != CommandKind::Cancel
                    && (self.incoming_ns[0] >= self.operating_end_ns
                        || (0..2).filter_map(|side| self.command_receipt(side)).any(|receipt| {
                            waiting.after_ack.contains(&receipt.command)
                                && receipt.window_ns[0] >= self.operating_end_ns
                        }));
                if misses_send_window {
                    constrained.deferred[side] = None;
                    constrained.resolve_dependencies(waiting.command.id, false);
                }
            }
        }
        constrained.deferred
    }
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
        let capital = self.capital_atoms(state, margin_mark)?;
        let mut value = ValueVector::zero();
        value.resources[CAPITAL_SECONDS] = Interval::from_integer(capital)
            .div_positive(self.money_units()?)?.mul(seconds)?;
        Ok(value)
    }

    fn capital_atoms(&self, state: &State, margin_mark: i64) -> Result<i128> {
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
                state.awaiting_receipt[side].is_none()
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

    fn tail_value(&self, state: &State, path: UnresolvedPath) -> Result<ValueVector> {
        let value = (self.unresolved_tail)(state, path)?;
        value.validate()?;
        Ok(value)
    }

    fn price_tail(
        &self,
        total: &mut ValueVector,
        state: &State,
        path: UnresolvedPath,
        mass: Interval,
    ) -> Result<()> {
        *total = total.add(&self.tail_value(state, path)?.scale(mass)?)?;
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


}

impl TerminalLaw {
    /// Get the economic value vector for this terminal law
    pub(crate) fn economics(&self) -> Option<&ValueVector> {
        self.economics.as_ref()
    }

    /// Successor law for a reference row. A row is available only when every
    /// probability enclosure terminates at the requested shared boundary and
    /// all mass remains inside the identified state support.
    pub(crate) fn reference_successors(
        &self,
        boundary_ns: u64,
    ) -> Result<Vec<(State, Interval)>> {
        if self.unresolved_probability.upper > 0.0 {
            return Err("Unknown: reference row has unresolved successor probability".into());
        }
        let EconomicMasses::Materialized(masses) = &self.economic_masses else {
            return Err("Unknown: reference row uses a non-materialized economic partition".into());
        };
        let mut successors = BTreeMap::<State, Interval>::new();
        for (&(state, reason, support_ns), &mass) in masses {
            if !matches!(reason, StopReason::Review | StopReason::OperatingEnd)
                || support_ns != [boundary_ns; 2]
                || state.time != boundary_ns
            {
                return Err("Unknown: reference probability mass does not terminate at the shared boundary".into());
            }
            let mass = mass.probability()?;
            if mass.upper > 0.0 {
                let entry = successors.entry(state).or_insert(Interval::point(0.0));
                *entry = entry.add(mass)?.probability()?;
            }
        }
        if !Interval::sum(successors.values().copied())?.contains(1.0) {
            return Err("Unknown: reference successor support does not enclose unit mass".into());
        }
        Ok(successors.into_iter().collect())
    }

    /// Retain a shared opening partition only while every cell has the
    /// same private opening state. The unread suffixes may differ in their
    /// receipt windows. Their quantity bounds do not create new path mass.
    pub(in crate::control) fn compact_open_post_cells(
        &self,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        let Some((opening_ns, market, inventory)) = self.opening else {
            return Ok(None);
        };
        let EconomicMasses::Materialized(opening_masses) = &self.economic_masses else {
            return Ok(None);
        };
        if opening_masses.is_empty() {
            return Ok(None);
        }
        work.charge(opening_masses.len())?;
        let mut masses = BTreeMap::<_, Interval>::new();
        let mut common_state = None;
        let time = [opening_ns, self.stopping.horizon()];
        for (&(mut state, reason, _), &mass) in opening_masses {
            let StopReason::UnidentifiedSupport { incoming_ns, public } = reason else {
                return Ok(None);
            };
            if incoming_ns != [opening_ns; 2] || public.resource_limited
                || state.market != market || state.inventory != inventory
                || state.orders != [None; 2] || state.deferred != [None; 2]
                || state.awaiting_receipt != [None; 2] || state.fills != [0; 2]
                || state.last_funding_ns.is_some()
                || state.pending == [None; 2]
                || state.pending.iter().flatten().any(|command| {
                    command.kind != CommandKind::Post || command.replacement.is_none()
                })
            {
                return Ok(None);
            }
            // Every cell retains the full unread suffix. Only combine
            // public cells whose receipt and other remaining support agree.
            state.time = time[1];
            if *common_state.get_or_insert(state) != state {
                return Ok(None);
            }
            let reason = StopReason::UnidentifiedSupport {
                incoming_ns,
                public: PublicSuccessorSupport {
                    source: RowSource::Unresolved,
                    trade: None,
                    depth_history_matches_cut: false,
                    mark_history_matches_cut: false,
                    receipts: public.receipts,
                    resource_limited: false,
                },
            };
            let key = (state, reason, time);
            if let Some(held) = masses.get_mut(&key) {
                *held = held.add(mass)?.probability()?;
            } else {
                reserve_solver_items::<(EconomicCell, Interval)>(work, 1)?;
                masses.insert(key, mass);
            }
        }

        let opening = common_state.ok_or("shared Post partition has no opening state")?;
        let requested = opening.pending.map(|command| command.and_then(|command| command.replacement));
        let prices = requested.map(|order| order.map(|order| order.price_ticks));
        let quantities = requested.map(|order| order.map_or(0, |order| order.lots));
        let mut eligible = [Interval::point(0.0); 2];
        let mut excluded = eligible;
        for (&(state, reason, time), &mass) in &masses {
            let path = self.stopping.unresolved(reason, time)
                .ok_or("shared Post partition lost its unread suffix")?;
            for side in 0..2 {
                let total = if path.remaining_fill_capacity(&state, side)? == 0 {
                    &mut excluded[side]
                } else {
                    &mut eligible[side]
                };
                *total = total.add(mass)?;
            }
        }
        let mut fill_tail_support = [Interval::point(0.0); 2];
        for side in 0..2 {
            let upper = eligible[side].upper.min(Interval::point(1.0).sub(excluded[side])?.upper);
            fill_tail_support[side] = Interval::new(0.0, upper)?.probability()?;
        }
        reserve_solver_items::<OpenPostPartition>(work, 1)?;
        // The reused partition starts from the same private and public
        // clocks. Only fully rejected Posts have a certified earlier
        // settlement here, and their receipt windows do not depend on Q.
        let elapsed_seconds = self.economic_elapsed_seconds(work)?;
        let partition = Arc::new(OpenPostPartition { masses, prices, fill_tail_support, elapsed_seconds });
        Ok(Some(Self {
            stopping: self.stopping,
            opening: self.opening,
            states: BTreeMap::new(),
            unresolved_probability: self.unresolved_probability,
            economics: None,
            economic_masses: EconomicMasses::OpenPosts { partition, quantities },
        }))
    }

    /// Change both requested quantities on the same joint cells. Reprice
    /// the economic flows which depend on those quantities and keep the
    /// common mass table in place for the signed continuation read.
    pub(in crate::control) fn reprice_open_posts(
        &self,
        prices: [Option<i64>; 2],
        quantities: [u64; 2],
        mut tail: impl FnMut(&State, UnresolvedPath) -> Result<ValueVector>,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        let EconomicMasses::OpenPosts { partition, .. } = &self.economic_masses else {
            return Ok(None);
        };
        if partition.prices != prices
            || (0..2).any(|side| prices[side].is_some() != (quantities[side] > 0))
        {
            return Ok(None);
        }
        let economic_masses = EconomicMasses::OpenPosts {
            partition: Arc::clone(partition),
            quantities,
        };
        reserve_tail_mixture(economic_masses.len(), work)?;
        let mut economics = ValueVector::zero();
        economics.resources[REQUESTS] = Interval::point(prices.iter().flatten().count() as f64);
        let mut tails = Vec::with_capacity(economic_masses.len());
        for ((state, reason, time), mass) in economic_masses.iter() {
            let path = self.stopping.unresolved(reason, time)
                .ok_or("shared Post cell lost its unread suffix")?;
            let value = tail(&state, path)?;
            value.validate()?;
            tails.push((mass, value));
        }
        economics = economics.add(&conditional_tail_value(&tails, &mut MixtureScratch::default())?)?;
        Ok(Some(Self {
            stopping: self.stopping,
            opening: self.opening,
            states: BTreeMap::new(),
            unresolved_probability: self.unresolved_probability,
            economics: Some(economics),
            economic_masses,
        }))
    }

    /// Expected time to the stop on the same probability cells as the
    /// valuation. An unread suffix may stop anywhere between its last
    /// committed state and the propagation deadline.
    pub(crate) fn economic_elapsed_seconds(&self, work: &mut dyn SolverWork) -> Result<Interval> {
        if let EconomicMasses::OpenPosts { partition, .. } = &self.economic_masses {
            work.charge(1)?;
            return Ok(partition.elapsed_seconds);
        }
        let (opening, _, _) = self.opening.ok_or("joint law has no common opening time")?;
        let horizon = self.stopping.horizon().checked_sub(opening)
            .ok_or("joint stopping horizon precedes its opening time")?;
        let seconds = |ns| Interval::from_integer(i128::from(ns))
            .div_positive(Interval::point(1_000_000_000.0));
        work.charge(self.economic_masses.len())?;
        seconds(horizon)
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
        if let EconomicMasses::OpenPosts { partition, quantities } = &self.economic_masses {
            work.charge(1)?;
            // On the eligible cells any fill from 0 to Q remains possible.
            // Every positive tail through Q has the same interval bound.
            let probability = partition.fill_tail_support[side];
            let quantity = Interval::from_integer(i128::from(quantities[side]));
            return Ok(FillMoments {
                probability,
                lots: probability.mul(quantity)?.max(Interval::point(0.0)),
                lots_squared: probability.mul(quantity.square()?)?.max(Interval::point(0.0)),
            });
        }
        work.charge(self.economic_masses.len())?;
        let mut probability = Interval::point(0.0);
        let mut lots = Interval::point(0.0);
        let mut lots_squared = Interval::point(0.0);
        for ((state, reason, time), mass) in self.economic_masses.iter() {
            let observed = state.fills[side];
            let mut maximum = observed;
            if let Some(path) = self.stopping.unresolved(reason, time) {
                maximum = maximum
                    .checked_add(path.remaining_fill_capacity(&state, side)?)
                    .ok_or("joint fill forecast support overflow")?;
            }
            if observed > 0 {
                probability = probability.add(mass)?;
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

    /// Compare laws from the same cut and frozen model, with shared market
    /// IDs and continuation coordinates. The caller must use the same
    /// market-ID mapping, economics, constraints, and continuation functions
    /// for both laws. `unresolved_continuation` receives the remaining-time
    /// support at the tail's stop and must enclose value after that stop
    /// across every reachable successor. Bound the unmatched
    /// continuation against its signed mass and retain the within-cell value
    /// spread on overlapping mass. Both laws use the same reference
    /// coordinates at the common endpoint.
    pub(crate) fn economic_difference(
        &self,
        reference: &Self,
        constraints: &OperatingConstraints,
        mut continuation: impl FnMut(&State, StopReason, [u64; 2], &mut dyn SolverWork) -> Result<Interval>,
        mut unresolved_continuation: impl FnMut(&State, UnresolvedPath, [u64; 2], &mut dyn SolverWork) -> Result<Interval>,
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
        let mut value_center = None;
        let mut support: Option<Interval> = None;
        let mut positive_mass = zero;
        let mut negative_mass = zero;
        loop {
            let ((state, reason, [first, last]), positive, negative) = match (candidate.peek(), baseline.peek()) {
                (Some(&a), Some(&b)) if a.0 == b.0 => {
                    candidate.next();
                    baseline.next();
                    (a.0, a.1, b.1)
                }
                (Some(&a), Some(&b)) if a.0 < b.0 => {
                    candidate.next();
                    (a.0, a.1, zero)
                }
                (Some(&a), None) => {
                    candidate.next();
                    (a.0, a.1, zero)
                }
                (_, Some(&b)) => {
                    baseline.next();
                    (b.0, zero, b.1)
                }
                (None, None) => break,
            };
            work.charge(1)?;
            let mass = positive.sub(negative)?;
            let overlap = positive.upper.min(negative.upper);
            if mass == zero && overlap == 0.0 {
                continue;
            }
            let horizon = self.stopping.horizon();
            let remaining = [self.stopping.operating_end_ns - horizon; 2];
            let next = if let Some(path) = self.stopping.unresolved(reason, [first, last]) {
                unresolved_continuation(&state, path, remaining, work)?
            } else {
                if [first, last] != [horizon; 2] {
                    return Err("joint continuation was read before its common endpoint".into());
                }
                continuation(&state, reason, remaining, work)?
            };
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


}

/// Events include the no-arrival atom at the requested horizon. A state
/// is settled only at that common time, including any outstanding command.
#[cfg(test)]
pub(crate) fn propagate(
    start: State,
    horizon: u64,
    mut events: impl FnMut(&State) -> Result<Vec<Event>>,
    work: &mut dyn SolverWork,
) -> Result<TerminalLaw> {
    propagate_until(
        [(start, 1.0, None)],
        Stopping {
            operating_end_ns: horizon,
            boundary: ReviewBoundary { scheduled_ns: horizon },
        },
        |state, _, _| Ok(events(state)?.into_iter().map(ConditionalEvent::from).collect()),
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
            economics.price_tail(total, &state, path, bound)?;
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
            let reason = stopping.at(&state, true);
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
    let mut terminal: BTreeMap<State, f64> = BTreeMap::new();
    let mut economic_masses = BTreeMap::new();
    let mut tail_branches = Vec::new();
    let mut public_tail_groups = Vec::<(Interval, ValueVector)>::new();
    let mut tail_scratch = MixtureScratch::default();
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
            let reason = stopping.at(&state, true).unwrap_or(StopReason::BudgetTail);
            if let Some(path) = stopping.unresolved(reason, [state.time; 2]) {
                let value = economic_value.as_mut()
                    .ok_or("economic initial tail has no value accumulator")?;
                model.price_tail(value, &state, path, bound)?;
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
            unresolved_probability,
            economics: economic_value,
            economic_masses: EconomicMasses::Materialized(economic_masses),
        });
    }
    for (state, mass, bound) in initial {
        if bound.map_or(mass, |probability| probability.upper) == 0.0 {
            continue;
        }
        let reason = stopping.at(&state, true);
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
        public_tail_groups.clear();
        let preserve_public_mass = has_unresolved && rows.iter().all(|row| row.public_parent.is_some());
        let group_count = if preserve_public_mass {
            rows.chunk_by(|a, b| a.public_parent == b.public_parent).count()
        } else {
            0
        };
        let changes = rows.iter().map(|row| row.event.changes.len()).sum::<usize>();
        let preflight = work.charge(rows.len().saturating_add(changes))
            .and_then(|()| {
                if has_unresolved { reserve_tail_mixture(rows.len(), work) } else { Ok(()) }
            })
            .and_then(|()| reserve_tail_mixture(group_count, work))
            .and_then(|()| reserve_solver_items::<(FrontierKey, PathMass)>(work, rows.len()))
            .and_then(|()| reserve_solver_items::<(State, f64)>(work, rows.len()))
            .and_then(|()| reserve_solver_items::<((State, StopReason, [u64; 2]), Interval)>(work, rows.len()));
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
                    stopping,
                    work,
                )?;
                break;
            }
            return Err(error);
        }
        if has_unresolved && tail_branches.capacity() < rows.len() {
            tail_branches.try_reserve_exact(rows.len())
                .map_err(|_| "joint tail mixture allocation failed")?;
        }
        if public_tail_groups.capacity() < group_count {
            public_tail_groups.try_reserve_exact(group_count)
                .map_err(|_| "joint public tail mixture allocation failed")?;
        }
        let mut current_parent = None;
        let mut record_tail = |parent: Option<(usize, Interval)>, probability, tail: ValueVector| -> Result<()> {
            if preserve_public_mass {
                let (index, mass) = parent.ok_or("joint tail lost its public parent")?;
                if current_parent == Some(index) {
                    let (_, hull) = public_tail_groups.last_mut()
                        .ok_or("joint tail lost its public group")?;
                    *hull = hull.hull(&tail)?;
                } else {
                    public_tail_groups.push((mass, tail.clone()));
                    current_parent = Some(index);
                }
            }
            tail_branches.push((probability, tail));
            Ok(())
        };
        let row_count = rows.len();
        let mut total = 0.0;
        for row in rows {
            let ConditionalEvent {
                event: row,
                probability,
                public_parent,
                time_support_ns: [first, last],
                holding_moment,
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
                let tail = model.tail_value(&state, path)?;
                record_tail(public_parent, probability, tail)?;
                unresolved_probability = unresolved_probability.add(bound)?.probability()?;
                let entry = frontier.entry((last, first, 0, next, Some(reason)));
                add_mass(entry.or_default(), 0.0, Some(bound))?;
                continue;
            }
            if has_unresolved {
                // This edge is accounted for below. The suffix mixture still
                // needs its probability as the complement of unread branches.
                record_tail(public_parent, probability, ValueVector::zero())?;
            }
            let mut mark = exact_mark;
            // The old inventory and working margin persist throughout the
            // cell. Integrate their lease against the raw holding-time
            // moment, rather than assigning its mean to the full weight.
            if economics.is_some() && state.inventory != 0 {
                return Err("Unknown: joint path lacks economic-price cash and risk".into());
            }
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
                if let Change::OfficialMark { exact_atoms } = change {
                    if mark.is_none() || exact_atoms <= 0 {
                        return Err("invalid joint Official Mark update".into());
                    }
                    mark = Some(exact_atoms);
                    continue;
                }
                let fill = next.apply([first, last], change)?;
                if matches!(change, Change::Send { .. }) && let Some(edge) = &mut edge {
                    edge.resources[REQUESTS] = edge.resources[REQUESTS].add(Interval::point(1.0))?;
                }
                if fill.is_some() && economics.is_some() {
                    return Err("Unknown: joint fill lacks economic-price cash and risk".into());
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
            }
            let reason = stopping.at(&next, timed_atom);
            let next_layer = if time_support == [first, last] {
                layer.checked_add(1).ok_or("joint time-cell layer overflow")?
            } else {
                0
            };
            let entry = frontier.entry((last, first, next_layer, next, reason));
            add_mass(entry.or_default(), weight, weight_bound)?;
        }
        if has_unresolved {
            let mut suffix = conditional_tail_value(&tail_branches, &mut tail_scratch)?;
            if preserve_public_mass {
                let by_public = conditional_tail_value(&public_tail_groups, &mut tail_scratch)?;
                suffix = suffix.intersect(&by_public)?;
            }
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
        unresolved_probability,
        economics: economic_value,
        economic_masses: EconomicMasses::Materialized(economic_masses),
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
        assert!(propagate(state, 1, |_| unreachable!(), &mut budget)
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
            let law = propagate(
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
            assert_eq!(expectation(|s| s.fills[0] as i64), 0.5);
            assert_eq!(expectation(|s| s.fills[1] as i64), 0.5);
            assert_eq!(expectation(|s| (s.fills[0] * s.fills[1]) as i64), both);
            assert_eq!(expectation(|s| s.inventory.pow(2)), risk);
            assert_eq!(expectation(|s| -s.inventory.pow(2)), -risk);
        }
    }
}
