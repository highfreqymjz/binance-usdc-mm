//! Common-time fill law on a sparse frontier. The market node names the
//! conditional law of the next marked event, including its holding time.
use super::{PublicSuccessorSupport, Result, RowSource, SolverWork, reserve_solver_items};
use crate::contracts::Contract;
use crate::joint::control::OrderKey;
use crate::control::{
    fill::FillMoments,
    interval::Interval,
    terminal::BookedFunding,
    reward::{
        AccountingMark, CAPITAL_SECONDS, EconomicPrice, MakerFee, MixtureScratch,
        OperatingConstraints, REQUESTS, ValueVector, capital_money_seconds, economic_execution,
        economic_margin_atoms, economic_opening_order_reserve_atoms, economic_quote_change,
        execution_cash, inventory_basis,
        reconcile_wealth_change, wealth_change,
    },
};
use crate::control::inventory::{solver_resource_exhausted, reserve_solver_buffers};
use std::collections::BTreeMap;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Order {
    pub key: OrderKey,
    pub price_ticks: i64,
    pub ahead: u64,
    pub remaining: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct State {
    /// Index of the full public conditioning state, including the book and
    /// Hawkes memory. Interning may share only identical conditional laws.
    pub market: usize,
    pub economic_bbo_atoms: Option<[i64; 2]>,
    /// External displayed whole lots at the best bid and ask (own displayed
    /// quantity excluded; final design §3–§4: the visible same-price queue
    /// a new generation joins). None where the state does not track it.
    pub touch_lots: [Option<u64>; 2],
    pub official_mark_exact_atoms: Option<i128>,
    /// Absolute nanoseconds. For economic cells this is the upper endpoint;
    /// the frontier carries the full support separately.
    pub time: u64,
    pub orders: [Option<Order>; 2],
    pub pending: [Option<PendingCommand>; 2],
    /// Intents retained by Core before request activation.
    pub deferred: [Option<DeferredCommand>; 2],
    /// The known venue outcome and its clock, while the receipt is still owed.
    pub awaiting_receipt: [Option<AwaitingReceipt>; 2],
    /// Decision-clock support of a command sent inside this propagation
    /// (a released intent): its answer clock starts there. A command
    /// already in flight at the opening cut is anchored by the Core cut.
    pub sent_ns: [Option<[u64; 2]>; 2],
    /// Own fills that have happened but whose private report has not
    /// arrived (final design §3: "迟到回报按真实时间/代际条件更新"): the
    /// Trader still sees the order as it last saw it. Economic effects
    /// (inventory, cash) occur at the fill.
    pub unreported: [Option<Unreported>; 2],
    /// Bid and ask fills since this propagation's initial cut.
    pub fills: [u64; 2],
    pub inventory: i64,
    /// Latest Regular Funding settlement already included in path reward.
    /// Forward valuation models Regular Funding only (final design §2,
    /// crypto-perpetual scope); realized Special cash stays with the
    /// terminal and reconciliation boundaries.
    pub booked_funding: Option<BookedFunding>,
    /// Capital-neutral cash accrued since the propagation's opening cut.
    /// Keeping it on each branch preserves its dependence on the continuing
    /// portfolio. Its interval includes conditional fees and Funding.
    pub trading_cash_change: TradingCashChange,
}

/// The order as the Trader last saw it and the lots of that order (any of
/// its generations) filled since, unreported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Unreported {
    pub view: Order,
    pub lots: u64,
}

/// A finite interval with canonical endpoint identities for frontier keys.
/// The bit ordering is used only for deterministic identity comparison.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TradingCashChange([u64; 2]);

impl TradingCashChange {
    pub(crate) fn interval(self) -> Interval {
        Interval { lower: f64::from_bits(self.0[0]), upper: f64::from_bits(self.0[1]) }
    }

    fn add(self, change: Interval) -> Result<Self> {
        let sum = self.interval().add(change)?;
        let bits = [sum.lower, sum.upper].map(|value| {
            if value == 0.0 { 0 } else { value.to_bits() }
        });
        Ok(Self(bits))
    }
}

/// The command identity and the generation whose venue outcome is expected.
/// For Amend, generation is the proposed replacement; the command kind
/// also keeps the exact generation it targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PendingCommand {
    pub id: u64,
    pub kind: CommandKind,
    pub key: OrderKey,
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
    /// Reduce-only immediate-or-cancel taker order of the authorized
    /// disposal (final design §5.2): `replacement.lots` requested on its
    /// side (0 buys, 1 sells), answered once with its executed lots
    /// (`Change::Reduction`); it never rests.
    Reduce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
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
    pub key: OrderKey,
    pub price_ticks: i64,
    pub execution_price_atoms: Option<i64>,
    pub lots: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Change {
    /// Send one economic command and retain its intent until the receipt.
    Send { side: usize, command: PendingCommand },
    /// A held intent that can no longer become a venue order (a Maker
    /// intent released at or after the operating end), with its dependants.
    Abandon { side: usize, command: u64 },
    /// Economic BBO successor. None retains the absence of identified X.
    EconomicBbo(Option<[i64; 2]>),
    /// Native-precision Official Mark in identified event order.
    OfficialMark { exact_atoms: i128 },
    /// Fixed-inventory, fixed-Mark cash booked by the closing frontier of
    /// the settlement's actual time support.
    FundingRateSupport {
        settlement_ms: u64, window_ns: [u64; 2], rate: Interval,
    },
    /// The external displayed lots of one side's best level: set (a new
    /// level after a touch change), added to, or removed from (lots that
    /// left without a trade or were served at the touch, external part).
    LevelSet { side: usize, lots: u64 },
    /// The private report of a side's unreported fills arrives.
    Report { side: usize },
    LevelAdd { side: usize, lots: u64 },
    LevelRemove { side: usize, lots: u64 },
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
        key: OrderKey,
        lots: u64,
    },
    /// One identified Maker execution of an active order generation.
    Execution {
        side: usize,
        key: OrderKey,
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
    /// The answer of an in-flight protective reduction: `filled_lots`
    /// executed against the external book at `cost_ticks` from the mid
    /// summed over the filled lots (`DisposalDepthLaw::sweep`); the rest
    /// expired. The command resolves; dependants whose predecessor it is
    /// proceed.
    Reduction {
        side: usize,
        command: u64,
        filled_lots: u64,
        cost_ticks: f64,
    },
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Effect {
    Reject,
    Cancel,
    Replace(Order),
}

impl PendingCommand {
    fn matches_working(self, order: Option<Order>) -> bool {
        match self.kind {
            CommandKind::Post | CommandKind::Reduce => order.is_none(),
            CommandKind::Cancel => order.is_some_and(|working| working.key == self.key),
            CommandKind::Amend { previous_generation } => {
                previous_generation < self.key.generation && order.is_some_and(|working| {
                    working.key == OrderKey { id: self.key.id, generation: previous_generation }
                })
            }
        }
    }

    fn matches_observation(self, order: Option<Order>, receipt: Option<AwaitingReceipt>) -> bool {
        let original = match self.kind {
            CommandKind::Post | CommandKind::Reduce => None,
            CommandKind::Cancel => Some(self.key),
            CommandKind::Amend { previous_generation } => {
                if previous_generation >= self.key.generation {
                    return false;
                }
                Some(OrderKey { id: self.key.id, generation: previous_generation })
            }
        };
        let working = order.map(|order| order.key);
        match receipt.map(|receipt| receipt.outcome) {
            Some(CommandOutcome::Removed) => original.is_some() && working.is_none(),
            Some(CommandOutcome::Installed) => {
                !matches!(self.kind, CommandKind::Cancel | CommandKind::Reduce)
                    && working.is_none_or(|working| working == self.key)
            }
            None | Some(CommandOutcome::Rejected) => working.is_none() || working == original,
        }
    }

    fn has_valid_intent(self) -> bool {
        match self.kind {
            CommandKind::Cancel => self.replacement.is_none(),
            // A reduction may carry a protective limit; 0 marks none.
            CommandKind::Reduce => self.replacement.is_some_and(|order| order.price_ticks >= 0 && order.lots > 0),
            CommandKind::Post | CommandKind::Amend { .. } => {
                self.replacement.is_some_and(|order| order.price_ticks > 0 && (order.lots > 0 || matches!(self.kind, CommandKind::Amend { .. })))
            }
        }
    }
}

/// Book one Regular Funding settlement on a path: identities strictly
/// increase and clock supports do not overlap a prior booking.
fn book_regular_funding(booked: &mut Option<BookedFunding>, payment: BookedFunding) -> Result<()> {
    let [earliest_ns, latest_ns] = payment.time_support_ns;
    if payment.settlement_ms == 0 || earliest_ns > latest_ns
        || booked.is_some_and(|prior| {
            prior.settlement_ms >= payment.settlement_ms || prior.time_support_ns[1] > earliest_ns
        })
    {
        return Err("invalid or repeated Funding settlement identity or clock support".into());
    }
    *booked = Some(payment);
    Ok(())
}

impl State {
    /// Apply one change outside a propagation, for successor producers
    /// that need the private coordinates a change leaves.
    pub(crate) fn apply_change(&mut self, time_support: [u64; 2], change: Change) -> Result<Option<Fill>> {
        self.apply(time_support, change)
    }

    #[cfg(test)]
    pub(crate) fn apply_for_test(&mut self, change: Change) {
        self.apply([self.time; 2], change).expect("valid joint test change");
    }

    fn economic_price(&self) -> Result<Option<EconomicPrice>> {
        self.economic_bbo_atoms.map(|[bid, ask]| EconomicPrice::from_bbo_atoms(bid, ask)).transpose()
    }

    pub(crate) fn settled(&self) -> bool {
        self.orders == [None; 2]
            && self.unreported == [None; 2]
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
            // An immediate-or-cancel reduction never rests to be served.
            CommandKind::Cancel | CommandKind::Reduce => Ok(working),
            CommandKind::Amend { .. } => Ok(working.max(replacement)),
        }
    }

    /// Drop a held intent that can no longer be sent, with its dependants.
    fn abandon_deferred(&mut self, side: usize) {
        if let Some(waiting) = self.deferred[side].take() {
            self.resolve_dependencies(waiting.command.id, false);
        }
    }

    /// An accepted answer to a command on the order carries the order's
    /// cumulative executed quantity: the side's unreported fills of that
    /// order are reported with it. A rejection carries none.
    fn receipt_reports_fills(&mut self, side: usize, command: PendingCommand, outcome: CommandOutcome) {
        if outcome != CommandOutcome::Rejected
            && self.unreported[side].is_some_and(|unreported| unreported.view.key.id == command.key.id)
        {
            self.unreported[side] = None;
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
            Change::EconomicBbo(_) | Change::OfficialMark { .. }
            | Change::FundingRateSupport { .. } => return Ok(None),
            Change::Report { side } => {
                let unreported = self.unreported.get_mut(side).ok_or("unknown side of a fill report")?;
                if unreported.take().is_none() {
                    return Err("a fill report with no unreported fill".into());
                }
                return Ok(None);
            }
            Change::LevelSet { side, lots } | Change::LevelAdd { side, lots } | Change::LevelRemove { side, lots } => {
                let level = self.touch_lots.get_mut(side).ok_or("unknown side of a displayed level")?;
                *level = Some(match change {
                    Change::LevelSet { .. } => lots,
                    Change::LevelAdd { .. } => level.ok_or("Unknown: the displayed level is not tracked")?
                        .checked_add(lots).ok_or("displayed level overflow")?,
                    _ => level.ok_or("Unknown: the displayed level is not tracked")?
                        .checked_sub(lots).ok_or("displayed level removal exceeds the level")?,
                });
                return Ok(None);
            }
            Change::Send { side, .. }
            | Change::Abandon { side, .. }
            | Change::RemoveAhead { side, .. }
            | Change::Serve { side, .. }
            | Change::ServeGeneration { side, .. }
            | Change::Execution { side, .. }
            | Change::Apply { side, .. }
            | Change::Receipt { side, .. }
            | Change::Resolve { side, .. }
            | Change::Reduction { side, .. } => side,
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
        if let Change::ServeGeneration { key, .. } = change
            && order.is_none_or(|working| working.key != key)
        {
            return Err("joint service generation mismatch".into());
        }
        match change {
            Change::EconomicBbo(_) | Change::OfficialMark { .. }
            | Change::FundingRateSupport { .. } | Change::LevelSet { .. } | Change::Report { .. }
            | Change::LevelAdd { .. } | Change::LevelRemove { .. } => unreachable!(),
            Change::Reduction { command, filled_lots, cost_ticks, .. } => {
                let pending = self.pending[side]
                    .filter(|pending| pending.id == command && pending.kind == CommandKind::Reduce)
                    .ok_or("joint reduction answers no in-flight reduction")?;
                let requested = pending.replacement.ok_or("joint reduction lacks its size")?.lots;
                if self.awaiting_receipt[side].is_some() || filled_lots > requested
                    || !(cost_ticks.is_finite())
                {
                    return Err("invalid joint reduction answer".into());
                }
                let filled = i128::from(filled_lots);
                let next = i128::from(self.inventory) + if side == 0 { filled } else { -filled };
                // Reduce-only: the position moves toward zero, never past it.
                if next.signum() * i128::from(self.inventory).signum() < 0
                    || next.abs() > i128::from(self.inventory).abs()
                {
                    return Err("joint reduction would increase or reverse the position".into());
                }
                self.inventory = next.try_into().map_err(|_| "joint inventory overflow")?;
                self.pending[side] = None;
                self.sent_ns[side] = None;
                // An IOC answer is final: dependants proceed after it.
                self.resolve_dependencies(command, true);
                return Ok(None);
            }
            Change::Send { command, .. } => {
                let deferred = self.deferred[side]
                    .filter(|deferred| deferred.command.id == command.id);
                if self.pending[side].is_some()
                    || self.deferred[1 - side].is_some_and(|waiting| waiting.command.id == command.id)
                    || !(command.matches_working(*order)
                        // A command the Trader sends to an order it still
                        // sees, whose fill is unreported.
                        || (order.is_none() && command.kind != CommandKind::Post && command.kind != CommandKind::Reduce
                            && command.matches_working(self.unreported[side].map(|unreported| unreported.view))))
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
                self.sent_ns[side] = Some(time_support);
            }
            Change::Abandon { command, .. } => {
                if !self.deferred[side].is_some_and(|waiting| waiting.command.id == command) {
                    return Err("joint abandoned intent is not held".into());
                }
                self.abandon_deferred(side);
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
                let (fill, execution_price_atoms) = if let Change::Execution { key, price_atoms, .. } = change {
                    if working.key != key || price_atoms <= 0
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
                let key = working.key;
                let price_ticks = working.price_ticks;
                // An identified execution is the report itself; model
                // service is reported later (`Change::Report`).
                if fill > 0 && execution_price_atoms.is_none() {
                    // The view stays the order the Trader last saw; fills of
                    // a later generation of the same order add to the lots
                    // its next report carries.
                    let view = *working;
                    let unreported = self.unreported[side].get_or_insert(Unreported { view, lots: 0 });
                    if unreported.view.key.id != key.id {
                        return Err("Unknown: fills of two orders unreported on one side".into());
                    }
                    unreported.lots = unreported.lots.checked_add(fill).ok_or("unreported fill overflow")?;
                }
                working.remaining -= fill;
                if self.awaiting_receipt[side].is_none()
                    && let Some(command) = &mut self.pending[side]
                    && command.key.id == key.id
                    && matches!(command.kind, CommandKind::Amend { previous_generation } if previous_generation == key.generation)
                    && let Some(requested) = &mut command.replacement
                {
                    requested.lots = requested.lots.saturating_sub(fill);
                }
                if let Some(deferred) = &mut self.deferred[side]
                    && deferred.command.key.id == key.id
                    && matches!(deferred.command.kind, CommandKind::Amend { previous_generation } if previous_generation == key.generation)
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
                    key,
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
                            CommandKind::Cancel => pending.key.generation,
                            CommandKind::Amend { previous_generation } => previous_generation,
                            CommandKind::Post | CommandKind::Reduce => {
                                return Err("joint Post or reduction cannot cancel a working generation".into());
                            }
                        };
                        let target = OrderKey { id: pending.key.id, generation: cancelled_generation };
                        if order.is_some_and(|working| working.key != target) {
                            return Err("joint cancel effect does not match its generation".into());
                        }
                        *order = None;
                        CommandOutcome::Removed
                    }
                    Effect::Replace(next) => {
                        let can_replace = match pending.kind {
                            CommandKind::Post => order.is_none(),
                            CommandKind::Cancel | CommandKind::Reduce => false,
                            CommandKind::Amend { previous_generation } => {
                                previous_generation < next.key.generation && order.is_some_and(|old| {
                                    old.key == OrderKey { id: pending.key.id, generation: previous_generation }
                                })
                            }
                        };
                        if next.price_ticks <= 0
                            || next.remaining == 0
                            || next.key != pending.key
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
                    self.sent_ns[side] = None;
                    self.receipt_reports_fills(side, pending, outcome);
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
                let pending = self.pending[side].take().expect("checked above");
                self.sent_ns[side] = None;
                self.awaiting_receipt[side] = None;
                self.receipt_reports_fills(side, pending, receipt.outcome);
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
    /// If an X jump and a fill cannot be ordered, the producer must retain
    /// the feasible orders as separate conditional branches.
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

    pub(super) fn validate(self, opening_ns: u64, operating_end_ns: u64, horizon_seconds: f64) -> Result<()> {
        if self.scheduled_ns > operating_end_ns
            || self.scheduled_ns.checked_sub(opening_ns)
                .is_none_or(|duration| duration == 0 || duration as f64 / 1e9 != horizon_seconds)
        {
            return Err("Unknown: economic review deadline differs from its kernel horizon".into());
        }
        Ok(())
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

#[derive(Clone, Copy, PartialEq, Eq)]
struct OpeningCondition {
    time: u64,
    market: usize,
    inventory: i64,
    economic_bbo_atoms: Option<[i64; 2]>,
    official_mark_exact_atoms: Option<i128>,
    booked_funding: Option<BookedFunding>,
    trading_cash_change: TradingCashChange,
}

/// A single horizon retains residual order and command obligations. Scalar
/// inventory reads are valid only when the other continuation coordinates
/// coincide; callers needing those coordinates can read the states instead.
pub(crate) struct TerminalLaw {
    stopping: Stopping,
    /// Shared information cut for comparisons. Orders and pending commands
    /// may differ by action, while market, time, and inventory must match.
    opening: Option<OpeningCondition>,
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

/// Quantity-nested fill tails of one stopping law (`TerminalLaw::economic_fill_tails`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FillTails {
    /// tail[side][k − 1] = T_k = P(F_side ≥ k), k = 1..=Q_side.
    pub tail: [Vec<Interval>; 2],
    /// price[side][k − 1] = C_k = E[(X_stop − X_open) 1{F_side ≥ k}], native price atoms.
    pub price: [Vec<Interval>; 2],
    /// joint[i][j] = T_ij = P(F_b ≥ i, F_a ≥ j), i = 0..=Q_b, j = 0..=Q_a.
    pub joint: Vec<Vec<Interval>>,
}

impl FillTails {
    /// E[F], E[F²] and E[F ΔX] of one side at a nested quantity q ≤ Q.
    pub(crate) fn moments(&self, side: usize, q: u64) -> Result<[Interval; 3]> {
        let q = usize::try_from(q).map_err(|_| "joint fill tail quantity overflow")?;
        if side >= 2 || q > self.tail[side].len() {
            return Err("joint fill tail moment outside its propagated quantity".into());
        }
        let mut moments = [Interval::point(0.0); 3];
        for k in 0..q {
            let tail = self.tail[side][k];
            moments[0] = moments[0].add(tail)?;
            moments[1] = moments[1].add(tail.scale((2 * k + 1) as f64)?)?;
            moments[2] = moments[2].add(self.price[side][k])?;
        }
        Ok(moments)
    }

    /// E[F_b F_a] at nested quantities.
    pub(crate) fn cross_moment(&self, quantities: [u64; 2]) -> Result<Interval> {
        let [b, a] = quantities.map(|q| usize::try_from(q).unwrap_or(usize::MAX));
        if b >= self.joint.len() || self.joint.first().is_none_or(|row| a >= row.len()) {
            return Err("joint cross moment outside its propagated quantities".into());
        }
        let mut total = Interval::point(0.0);
        for row in &self.joint[1..=b] {
            for value in &row[1..=a] {
                total = total.add(*value)?;
            }
        }
        Ok(total)
    }
}

/// Conditional facts needed to price the same paths as the stopping law.
pub(crate) struct PathEconomics<'a> {
    pub contract: &'a Contract,
    pub maker_fee: MakerFee,
    pub requests_at_cut: u32,
    /// Prices of the scored reward: refinement expands first the unread
    /// state whose suffix contributes most to the scored value width.
    pub constraints: &'a OperatingConstraints,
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
    pub(super) fn deadline_ns(self) -> u64 {
        Stopping { operating_end_ns: self.operating_end_ns, boundary: self.boundary }.horizon()
    }

    /// Every fill the state's working order, command in flight and
    /// retained waiting intent can still produce on this unread path. The
    /// answer of a command in flight is an explicit successor of the
    /// propagation, so an unread path keeps the whole command support.
    pub(crate) fn remaining_fill_capacity(self, state: &State, side: usize) -> Result<u64> {
        let active = state.active_fill_capacity(side)?;
        let waiting = self.retained_deferred(state)[side].and_then(|deferred| deferred.command.replacement)
            .map_or(0, |requested| requested.lots);
        active.checked_add(waiting).ok_or_else(|| "joint deferred fill support overflow".into())
    }

    pub(crate) fn retained_deferred(self, state: &State) -> [Option<DeferredCommand>; 2] {
        let mut constrained = *state;
        if self.deadline_ns() == self.operating_end_ns && self.incoming_ns[0] >= self.operating_end_ns {
            // A Maker intent that still needs an ACK at or after the
            // exclusive send deadline cannot become a venue order.
            // Rejecting its dependency chain here affects only the valued
            // set of possible sends. Core retains its own command state.
            for side in 0..constrained.deferred.len() {
                let Some(waiting) = constrained.deferred[side] else { continue };
                if waiting.command.kind != CommandKind::Cancel {
                    constrained.deferred[side] = None;
                    constrained.resolve_dependencies(waiting.command.id, false);
                }
            }
        }
        constrained.deferred
    }
}

/// Per-event economic pricing shared by every joint consumer (#410
/// primitives): the X move of held inventory with its pre-jump risk, a
/// Maker execution against X at the venue fee, and the capital reserved
/// by a private state.
#[derive(Clone, Copy)]
pub(crate) struct EventPricing<'a> {
    pub contract: &'a Contract,
    pub maker_fee: MakerFee,
    /// The official taker schedule of the disposal's reductions; None
    /// where no reduction is priced (an ordinary segment).
    pub taker_fee: Option<MakerFee>,
}

impl EventPricing<'_> {
    pub(crate) fn quantity_atoms(&self, lots: impl Into<i128>) -> Result<i64> {
        i64::try_from(lots.into() * i128::from(self.contract.units().lot))
            .map_err(|_| "joint quantity atoms overflow".into())
    }

    pub(crate) fn price_move(
        &self, value: &mut ValueVector, inventory: i64,
        from: Option<EconomicPrice>, to: Option<EconomicPrice>,
    ) -> Result<()> {
        let (profit, risk) = economic_quote_change(
            self.contract, self.quantity_atoms(inventory)?, from, to,
        )?;
        value.profit = value.profit.add(profit)?;
        value.running_risk = value.running_risk.add(risk)?;
        Ok(())
    }

    /// Economic reward and net cash of one protective reduce-only sweep
    /// (final design §5.2, the authorized disposal): `lots` filled on
    /// order `side` (0 buys from the asks, 1 sells into the bids) at the external
    /// book's expected cost `cost_ticks` from the mid summed over the
    /// filled lots (`DisposalDepthLaw::sweep`), taken as the economic mid X
    /// (own orders are cancelled before the sweep). Average execution price
    /// X ∓ cost/lots ticks; the fee is the official taker fee at that
    /// price, enclosing schedule rounding over every lot partition (fee
    /// linear in price: the expected fee is the fee of the expected
    /// notional).
    pub(crate) fn taker_reduction(
        &self, price: Option<EconomicPrice>, side: usize, lots: u64, cost_ticks: f64,
    ) -> Result<(Interval, Interval)> {
        let taker = self.taker_fee.as_ref()
            .ok_or("Unknown: a protective reduction outside the terminal segment has no taker schedule")?;
        if side > 1 || !(cost_ticks.is_finite()) {
            return Err("invalid protective reduction".into());
        }
        if lots == 0 {
            return Ok((Interval::point(0.0), Interval::point(0.0)));
        }
        let x = price.ok_or("Unknown: protective reduction lacks its economic BBO")?;
        let quantity = self.quantity_atoms(lots)?;
        // Buying from the asks: execution above the mid; selling: below.
        let direction = if side == 0 { 1.0 } else { -1.0 };
        let tick = self.contract.units().tick as f64;
        let average_atoms = x.half_atoms() + direction * cost_ticks * tick / lots as f64;
        if !(average_atoms.is_finite() && average_atoms >= 1.0) {
            return Err("protective reduction price leaves the representable range".into());
        }
        let fee_at = |atoms: f64| -> Result<Interval> {
            let atoms = i64::try_from(atoms as i128).map_err(|_| "reduction price overflow")?;
            taker.execution(atoms, self.contract.units().lot)
                .and_then(|fee| fee.mul(Interval::from_integer(i128::from(lots))).ok())
                .ok_or_else(|| "protective reduction fee is not representable".into())
        };
        let fee = fee_at(average_atoms.floor())?.hull(fee_at(average_atoms.ceil())?);
        // Economic reward: s·q·(X − price) − fee = −q·cost·tick − fee.
        // The cost sums the per-lot distances: one lot's atoms times it.
        let lot = self.quantity_atoms(1u64)?;
        let slippage = super::super::reward::tick_offset_value(self.contract, lot, cost_ticks)?;
        let profit = Interval::point(0.0).sub(slippage)?.sub(fee)?;
        // Net cash: −signed q × price − fee, signed q = +q (buy) or −q (sell).
        let signed = if side == 0 { quantity } else { -quantity };
        let at_mid = x.inventory_value(self.contract, signed)?;
        let offset = slippage;
        let cash = Interval::point(0.0).sub(at_mid)?.sub(offset)?.sub(fee)?;
        Ok((profit, cash))
    }

    pub(crate) fn maker_execution(&self, price: Option<EconomicPrice>, fill: Fill) -> Result<(Interval, Interval)> {
        let quantity = self.quantity_atoms(fill.lots)?;
        let limit = fill.price_ticks.checked_mul(self.contract.units().tick)
            .ok_or("joint Maker limit price overflow")?;
        let (execution_price, fee) = if let Some(atoms) = fill.execution_price_atoms {
            if (fill.side == 0 && atoms > limit) || (fill.side == 1 && atoms < limit) {
                return Err("joint Maker execution violates its generation's limit".into());
            }
            (atoms, self.maker_fee.execution(atoms, quantity))
        } else {
            // Service identifies the order's limit and filled amount, but
            // not the partition of the amount into venue executions.
            let fee = self.maker_fee.split_lot(fill.price_ticks)
                .map(|fee| fee.mul(Interval::from_integer(i128::from(fill.lots))))
                .transpose()?;
            (limit, fee)
        };
        let fee = fee.ok_or("joint Maker execution fee is not representable")?;
        let signed_quantity = if fill.side == 0 { quantity } else { -quantity };
        Ok((
            economic_execution(self.contract, signed_quantity, price, execution_price, fee)?,
            execution_cash(self.contract, signed_quantity, execution_price, fee)?,
        ))
    }

    pub(crate) fn hold(&self, state: &State, margin_mark: i64, seconds: Interval, at_ns: u64) -> Result<ValueVector> {
        // On an identified path, actual working orders reserve economic
        // capital. The effect transition changes that set even while its
        // receipt is pending. Hard admission separately covers all reachable
        // old and replacement generations.
        let capital = self.capital_atoms(state, margin_mark, at_ns)?;
        let mut value = ValueVector::zero();
        value.resources[CAPITAL_SECONDS] = capital_money_seconds(self.contract, capital, seconds)?;
        Ok(value)
    }

    pub(crate) fn capital_atoms(&self, state: &State, margin_mark: i64, at_ns: u64) -> Result<i128> {
        let position = self.quantity_atoms(state.inventory)?;
        let mut capital = economic_margin_atoms(
            self.contract,
            position,
            margin_mark,
            std::iter::empty::<Result<(i8, i64, i64)>>(),
        )?;
        for side_index in 0..2 {
            let side = if side_index == 0 { 1 } else { -1 };
            let reserve = |price_ticks: i64, lots: u64| -> Result<i128> {
                let price = price_ticks.checked_mul(self.contract.units().tick)
                    .ok_or("joint order price overflow")?;
                economic_opening_order_reserve_atoms(
                    self.contract,
                    position,
                    side,
                    self.quantity_atoms(lots)?,
                    price,
                    at_ns,
                )
            };
            let working = state.orders[side_index]
                .map(|order| reserve(order.price_ticks, order.remaining))
                .transpose()?.unwrap_or(0);
            // A reduce-only market reduction can only shrink the position:
            // it reserves no opening capital.
            let pending = state.pending[side_index]
                .filter(|command| state.awaiting_receipt[side_index].is_none() && command.kind != CommandKind::Reduce)
                .and_then(|command| command.replacement.map(|order| (command, order)))
                .map(|(command, order)| reserve(order.price_ticks, order.lots)
                    .map(|amount| (command, amount)))
                .transpose()?;
            let occupied = match pending {
                Some((command, replacement)) if matches!(command.kind,
                    CommandKind::Amend { previous_generation }
                        if state.orders[side_index].is_some_and(|order| {
                            order.key.id == command.key.id
                                && order.key.generation == previous_generation
                        })
                ) => working.max(replacement),
                Some((_, replacement)) => working.checked_add(replacement)
                    .ok_or("joint in-flight order capital overflow")?,
                None => working,
            };
            capital = capital.checked_add(occupied).ok_or("joint economic capital overflow")?;
        }
        Ok(capital)
    }

}

impl PathEconomics<'_> {
    fn pricing(&self) -> EventPricing<'_> {
        EventPricing { contract: self.contract, maker_fee: self.maker_fee, taker_fee: None }
    }

    fn quantity_atoms(&self, lots: impl Into<i128>) -> Result<i64> {
        self.pricing().quantity_atoms(lots)
    }

    fn price_move(
        &self, value: &mut ValueVector, inventory: i64,
        from: Option<EconomicPrice>, to: Option<EconomicPrice>,
    ) -> Result<()> {
        self.pricing().price_move(value, inventory, from, to)
    }

    fn maker_execution(&self, price: Option<EconomicPrice>, fill: Fill) -> Result<(Interval, Interval)> {
        self.pricing().maker_execution(price, fill)
    }

    fn reconcile_edge_profit(
        &self, opening: &State, closing: &State, direct_x: Interval, net_cash: Interval,
    ) -> Result<Interval> {
        if opening.inventory == closing.inventory
            && opening.economic_bbo_atoms == closing.economic_bbo_atoms
            && opening.official_mark_exact_atoms == closing.official_mark_exact_atoms
            && direct_x == Interval::point(0.0) && net_cash == Interval::point(0.0)
        {
            return Ok(direct_x);
        }
        let cut = |state: &State| -> Result<_> {
            let position = self.quantity_atoms(state.inventory)?;
            let mark = AccountingMark::from_exact_atoms(state.official_mark_exact_atoms
                .ok_or("Unknown: joint path lacks Official Mark for wealth reconciliation")?)?;
            Ok((
                mark.inventory_value(self.contract, position)?,
                inventory_basis(self.contract, position, state.economic_price()?, Some(mark))?,
            ))
        };
        let (opening_marked, opening_basis) = cut(opening)?;
        let (closing_marked, closing_basis) = cut(closing)?;
        let marked = wealth_change(opening_marked, closing_marked, net_cash)?;
        reconcile_wealth_change(direct_x, marked, opening_basis, closing_basis)
    }

    fn hold(&self, state: &State, margin_mark: i64, seconds: Interval) -> Result<ValueVector> {
        self.pricing().hold(state, margin_mark, seconds, state.time)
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

    fn funding_cash_support(&self, inventory: i64, rate: Interval, mark_exact_atoms: i128) -> Result<Interval> {
        AccountingMark::from_exact_atoms(mark_exact_atoms)?
            .funding_cash(self.contract, self.quantity_atoms(inventory)?, rate)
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
        work: &mut dyn SolverWork,
    ) -> Result<BTreeMap<State, Interval>> {
        if self.stopping.horizon() != boundary_ns {
            return Err("Unknown: reference law has a different shared boundary".into());
        }
        if self.unresolved_probability.upper > 0.0 {
            return Err("Unknown: reference row has unresolved successor probability".into());
        }
        let EconomicMasses::Materialized(masses) = &self.economic_masses else {
            return Err("Unknown: reference row uses a non-materialized economic partition".into());
        };
        work.charge(masses.len())?;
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
                if !successors.contains_key(&state) {
                    reserve_solver_items::<(State, Interval)>(work, 1)?;
                }
                let entry = successors.entry(state).or_insert(Interval::point(0.0));
                *entry = entry.add(mass)?.probability()?;
            }
        }
        if !Interval::sum(successors.values().copied())?.contains(1.0) {
            return Err("Unknown: reference successor support does not enclose unit mass".into());
        }
        Ok(successors)
    }

    /// Retain a shared opening partition only while every cell has the
    /// same private opening state. The unread suffixes may differ in their
    /// receipt windows. Their quantity bounds do not create new path mass.
    pub(in crate::control) fn compact_open_post_cells(
        &self,
        work: &mut dyn SolverWork,
    ) -> Result<Option<Self>> {
        let Some(opening) = self.opening else {
            return Ok(None);
        };
        let opening_ns = opening.time;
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
                || state.market != opening.market || state.inventory != opening.inventory
                || state.economic_bbo_atoms != opening.economic_bbo_atoms
                || state.official_mark_exact_atoms != opening.official_mark_exact_atoms
                || state.orders != [None; 2] || state.deferred != [None; 2]
                || state.awaiting_receipt != [None; 2] || state.fills != [0; 2]
                || state.booked_funding != opening.booked_funding
                || state.trading_cash_change != opening.trading_cash_change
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
        let opening = self.opening.ok_or("joint law has no common opening time")?.time;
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

    /// The quantity-nested economic sufficient statistics of final design
    /// §7 on the same stopping masses as the valuation. For a fixed price
    /// and common market, command and stop, the potential fill K of each
    /// side does not depend on the quantity posted, and F_Q = min(Q, K), so
    /// one law propagated at the largest candidate quantities serves every
    /// smaller nested quantity:
    ///   T_k = P(K ≥ k) = P(F ≥ k) for k ≤ Q,
    ///   C_k = E[(X_stop − X_open) 1{K ≥ k}] (native price atoms),
    ///   T_ij = P(F_b ≥ i, F_a ≥ j).
    /// EF = Σ_k T_k, EF² = Σ_k (2k − 1) T_k, E[F ΔX] = Σ_k C_k and
    /// E[F_b F_a] = Σ_{i,j≥1} T_ij follow from the prefixes. An identified
    /// stop contributes its exact fills and X; an unresolved one its fill
    /// support (observed through the remaining order and command capacity)
    /// and the declared economic price support `x_support2` (twice atoms),
    /// so no probability is dropped. A stop without an identified X uses
    /// the same support.
    pub(crate) fn economic_fill_tails(
        &self,
        quantities: [u64; 2],
        x_support2: [i128; 2],
        work: &mut dyn SolverWork,
    ) -> Result<FillTails> {
        if self.economics.is_none() || x_support2[0] > x_support2[1] {
            return Err("joint fill tails require an economic stopping law and a price support".into());
        }
        let opening = self.opening.ok_or("joint fill tails need one common opening state")?;
        let [bid, ask] = opening.economic_bbo_atoms
            .ok_or("Unknown: joint fill tails lack the opening economic price")?;
        let opening2 = i128::from(bid) + i128::from(ask);
        let half = |twice: i128| Interval::from_integer(twice).scale(0.5);
        let support_change = Interval::new(
            half(x_support2[0] - opening2)?.lower,
            half(x_support2[1] - opening2)?.upper,
        )?;
        let width = |q: u64| usize::try_from(q).map_err(|_| "joint fill tail quantity overflow");
        let (bid_width, ask_width) = (width(quantities[0])?, width(quantities[1])?);
        let cells = bid_width.saturating_add(1).saturating_mul(ask_width.saturating_add(1))
            .saturating_add(bid_width).saturating_add(ask_width);
        reserve_solver_items::<Interval>(work, cells.saturating_mul(2))?;
        let zero = Interval::point(0.0);
        let mut tails = FillTails {
            tail: [vec![zero; bid_width], vec![zero; ask_width]],
            price: [vec![zero; bid_width], vec![zero; ask_width]],
            joint: vec![vec![zero; ask_width + 1]; bid_width + 1],
        };
        let add = |certain: bool, possible: bool, mass: Interval, target: &mut Interval| -> Result<()> {
            if certain {
                *target = target.add(mass)?;
            } else if possible {
                *target = target.add(Interval::new(0.0, mass.upper)?)?;
            }
            Ok(())
        };
        if let EconomicMasses::OpenPosts { partition, quantities: posted } = &self.economic_masses {
            work.charge(cells)?;
            if (0..2).any(|side| posted[side] < quantities[side]) {
                return Err("joint fill tails exceed the shared open-post quantities".into());
            }
            // Every positive fill through Q stays possible on the eligible
            // cells; their X is not tracked by the open-post partition.
            let any = partition.fill_tail_support;
            for side in 0..2 {
                for k in 0..tails.tail[side].len() {
                    let mass = if k == 0 { any[side] } else { Interval::new(0.0, any[side].upper)? };
                    tails.tail[side][k] = mass;
                    tails.price[side][k] = Interval::new(0.0, mass.upper)?.mul(support_change)?;
                }
            }
            for (i, row) in tails.joint.iter_mut().enumerate() {
                for (j, value) in row.iter_mut().enumerate() {
                    *value = match (i, j) {
                        (0, 0) => Interval::point(1.0),
                        (_, 0) => tails.tail[0][i - 1],
                        (0, _) => tails.tail[1][j - 1],
                        _ => Interval::new(0.0, any[0].upper.min(any[1].upper))?,
                    };
                }
            }
            return Ok(tails);
        }
        work.charge(self.economic_masses.len().saturating_mul(cells.max(1)))?;
        for ((state, reason, time), mass) in self.economic_masses.iter() {
            let path = self.stopping.unresolved(reason, time);
            let mut observed = state.fills;
            let mut maximum = state.fills;
            if let Some(path) = path {
                for side in 0..2 {
                    maximum[side] = maximum[side]
                        .checked_add(path.remaining_fill_capacity(&state, side)?)
                        .ok_or("joint fill tail support overflow")?;
                }
            }
            for side in 0..2 {
                observed[side] = observed[side].min(quantities[side]);
                maximum[side] = maximum[side].min(quantities[side]);
            }
            let change = match (path, state.economic_bbo_atoms) {
                (None, Some([bid, ask])) => half(i128::from(bid) + i128::from(ask) - opening2)?,
                _ => support_change,
            };
            for side in 0..2 {
                for k in 1..=tails.tail[side].len() as u64 {
                    let certain = observed[side] >= k;
                    let possible = maximum[side] >= k;
                    add(certain, possible, mass, &mut tails.tail[side][k as usize - 1])?;
                    let price = &mut tails.price[side][k as usize - 1];
                    if certain {
                        *price = price.add(mass.mul(change)?)?;
                    } else if possible {
                        *price = price.add(Interval::new(0.0, mass.upper)?.mul(change)?)?;
                    }
                }
            }
            for (i, row) in tails.joint.iter_mut().enumerate() {
                for (j, value) in row.iter_mut().enumerate() {
                    let (i, j) = (i as u64, j as u64);
                    add(
                        observed[0] >= i && observed[1] >= j,
                        maximum[0] >= i && maximum[1] >= j,
                        mass, value,
                    )?;
                }
            }
        }
        for side in 0..2 {
            for value in &mut tails.tail[side] {
                *value = value.probability()?;
            }
        }
        for row in &mut tails.joint {
            for value in row {
                *value = value.probability()?;
            }
        }
        Ok(tails)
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

/// Expansion order of the economic frontier (#407 K3 refinement): a state's
/// share of the value width if it stopped unread now, its probability upper
/// bound times the width of its scored tail. Stopped states record at once;
/// a state with no finite tail is expanded before any finite one. Ties keep
/// the time order. Without economics every state ranks equal, which is the
/// time order.
#[derive(Clone, Copy, PartialEq)]
struct Refinement(f64);

impl Eq for Refinement {}

impl PartialOrd for Refinement {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Refinement {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.total_cmp(&other.0)
    }
}

type Refinements = std::collections::BinaryHeap<(Refinement, std::cmp::Reverse<FrontierKey>)>;

fn refinement(
    key: &FrontierKey,
    bound: Option<Interval>,
    economics: Option<&PathEconomics<'_>>,
    stopping: Stopping,
) -> Refinement {
    let (last, first, _, state, reason) = key;
    if reason.is_some() {
        return Refinement(f64::INFINITY);
    }
    let (Some(model), Some(bound)) = (economics, bound) else {
        return Refinement(0.0);
    };
    let width = stopping.unresolved(StopReason::BudgetTail, [*first, *last])
        .ok_or_else(|| "unread joint path has no budget stop".into())
        .and_then(|path| model.tail_value(state, path))
        .and_then(|tail| model.constraints.score(&tail))
        .map(|score| score.upper - score.lower);
    match width {
        // A tail that cannot be priced must not be left unread.
        Err(_) => Refinement(f64::INFINITY),
        Ok(width) if !width.is_finite() => Refinement(f64::INFINITY),
        Ok(width) => Refinement(bound.upper.max(0.0) * width.max(0.0)),
    }
}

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
    // Keys are chronological by cell. Successive events within a single
    // cell use successive layers, which keeps the actual duration
    // continuous even when two events share one nanosecond panel. States
    // are expanded in `Refinement` order: equal keys merge exactly while
    // both are unread, and a state reached again after its expansion is
    // expanded again with the new mass. Every recorded quantity is linear
    // in the incoming mass, so the order changes only which states the
    // resource stop leaves unread.
    let mut frontier = BTreeMap::<FrontierKey, PathMass>::new();
    let mut refinements = Refinements::new();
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
    let mut opening = None;
    let mut mixed_openings = false;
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
            if economics.is_some() {
                AccountingMark::from_exact_atoms(state.official_mark_exact_atoms
                    .ok_or("Unknown: joint opening lacks Official Mark")?)?;
                state.economic_price()?;
            }
            let condition = OpeningCondition {
                time: state.time,
                market: state.market,
                inventory: state.inventory,
                economic_bbo_atoms: state.economic_bbo_atoms,
                official_mark_exact_atoms: state.official_mark_exact_atoms,
                booked_funding: state.booked_funding,
                trading_cash_change: state.trading_cash_change,
            };
            mixed_openings |= *opening.get_or_insert(condition) != condition;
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
    let opening = if mixed_openings { None } else { opening };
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
        .and_then(|()| reserve_solver_items::<(FrontierKey, PathMass)>(work, initial.len()))
        .and_then(|()| reserve_solver_items::<(Refinement, std::cmp::Reverse<FrontierKey>)>(work, initial.len()));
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
            opening,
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
        let key = (state.time, state.time, 0, state, reason);
        let slot = frontier.entry(key).or_default();
        add_mass(slot, mass, bound)?;
        let merged = slot.1;
        refinements.push((refinement(&key, merged, economics, stopping), std::cmp::Reverse(key)));
    }
    loop {
        // A merged state is queued again at its larger mass; a stale entry
        // finds its state already expanded.
        let Some((_, std::cmp::Reverse(key))) = refinements.pop() else { break };
        let Some(path_mass) = frontier.remove(&key) else { continue };
        let ((incoming_last, incoming_first, layer, state, reason), (mass, mass_bound)) =
            (key, path_mass);
        let time_support = [incoming_first, incoming_last];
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
            .and_then(|()| reserve_solver_items::<(Refinement, std::cmp::Reverse<FrontierKey>)>(work, rows.len()))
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
                let key = (last, first, 0, next, Some(reason));
                add_mass(frontier.entry(key).or_default(), 0.0, Some(bound))?;
                refinements.push((Refinement(f64::INFINITY), std::cmp::Reverse(key)));
                continue;
            }
            if has_unresolved {
                // This edge is accounted for below. The suffix mixture still
                // needs its probability as the complement of unread branches.
                record_tail(public_parent, probability, ValueVector::zero())?;
            }
            // The old inventory and working margin persist throughout the
            // cell. Integrate their lease against the raw holding-time
            // moment, rather than assigning its mean to the full weight.
            if economics.is_some() && state.inventory != 0 && state.economic_bbo_atoms.is_none() {
                return Err("Unknown: joint opening inventory has no economic BBO price".into());
            }
            let mut edge = economics.map(|_| ValueVector::zero());
            let mut edge_cash = Interval::point(0.0);
            let holding = economics.map(|model| {
                let mark = AccountingMark::from_exact_atoms(state.official_mark_exact_atoms
                    .ok_or("Unknown: joint path lacks Official Mark")?)?;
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
            let mut quote_changed = false;
            for &change in &row.changes {
                if let Change::EconomicBbo(bbo_atoms) = change {
                    let previous_x = next.economic_price()?;
                    next.economic_bbo_atoms = bbo_atoms;
                    let next_x = next.economic_price()?;
                    if let (Some(model), Some(edge)) = (economics, &mut edge) {
                        model.price_move(edge, next.inventory, previous_x, next_x)?;
                    }
                    quote_changed = true;
                    continue;
                }
                if let Change::FundingRateSupport {
                    settlement_ms, window_ns: [earliest_ns, latest_ns], rate,
                } = change {
                    let (Some(model), Some(edge), Some(mark)) = (economics, &mut edge, next.official_mark_exact_atoms) else {
                        return Err("Funding rate support requires a conditional Official Mark".into());
                    };
                    if !timed_atom || latest_ns != row.time || earliest_ns <= incoming_last
                        || !state.settled() || row.changes.len() != 1
                    {
                        return Err("invalid joint Funding settlement window".into());
                    }
                    book_regular_funding(&mut next.booked_funding, BookedFunding {
                        settlement_ms,
                        time_support_ns: [earliest_ns, latest_ns],
                    })?;
                    let cash = model.funding_cash_support(next.inventory, rate, mark)?;
                    edge.profit = edge.profit.add(cash)?;
                    edge_cash = edge_cash.add(cash)?;
                    continue;
                }
                if let Change::OfficialMark { exact_atoms } = change {
                    AccountingMark::from_exact_atoms(exact_atoms)?;
                    next.official_mark_exact_atoms = Some(exact_atoms);
                    continue;
                }
                if matches!(change, Change::Reduction { .. }) {
                    return Err("Unknown: the path review does not price protective reductions".into());
                }
                let fill = next.apply([first, last], change)?;
                if matches!(change, Change::Send { .. }) && let Some(edge) = &mut edge {
                    edge.resources[REQUESTS] = edge.resources[REQUESTS].add(Interval::point(1.0))?;
                }
                if let (Some(fill), Some(model), Some(edge)) = (fill, economics, &mut edge) {
                    let (profit, cash) = model.maker_execution(next.economic_price()?, fill)?;
                    edge.profit = edge.profit.add(profit)?;
                    edge_cash = edge_cash.add(cash)?;
                }
            }
            if let (Some(model), Some(total), Some(mut edge), Some(holding), Some(incoming)) =
                (economics, &mut economic_value, edge, holding, mass_bound)
            {
                if next.market != state.market && !quote_changed {
                    return Err("joint market successor lacks an explicit economic BBO mark".into());
                }
                edge.profit = model.reconcile_edge_profit(&state, &next, edge.profit, edge_cash)?;
                next.trading_cash_change = state.trading_cash_change.add(edge_cash)?;
                let bound = weight_bound.ok_or("joint economic path weight is missing")?;
                *total = total.add(&holding.scale(incoming)?)?.add(&edge.scale(bound)?)?;
            }
            let reason = stopping.at(&next, timed_atom);
            let next_layer = if time_support == [first, last] {
                layer.checked_add(1).ok_or("joint time-cell layer overflow")?
            } else {
                0
            };
            let key = (last, first, next_layer, next, reason);
            let slot = frontier.entry(key).or_default();
            add_mass(slot, weight, weight_bound)?;
            let merged = slot.1;
            refinements.push((refinement(&key, merged, economics, stopping), std::cmp::Reverse(key)));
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
        opening,
        states: terminal,
        unresolved_probability,
        economics: economic_value,
        economic_masses: EconomicMasses::Materialized(economic_masses),
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn start() -> State {
        State {
            market: 0,
            economic_bbo_atoms: None,
            touch_lots: [None; 2],
            official_mark_exact_atoms: None,
            time: 0,
            orders: [Some(Order {
                key: OrderKey { id: 1, generation: 1 },
                price_ticks: 100,
                ahead: 0,
                remaining: 1,
            }); 2],
            pending: [None; 2],
            deferred: [None; 2],
            awaiting_receipt: [None; 2],
            sent_ns: [None; 2],
            unreported: [None; 2],
            fills: [0; 2],
            inventory: 0,
            booked_funding: None,
            trading_cash_change: TradingCashChange::default(),
        }
    }

    pub(crate) fn test_constraints() -> OperatingConstraints {
        OperatingConstraints {
            running_risk: 0.0,
            resources: vec![0.0; crate::control::reward::RESOURCE_DIMENSIONS.len()],
        }
    }

    pub(crate) fn test_contract() -> Contract {
        use crate::contracts::{AccountPolicy, Capabilities, FeeSchedule, MarginMode, PositionMode};
        use crate::joint::controller::Identity;
        use crate::rules::{LimitRules, Units};

        Contract {
            identity: Identity {
                venue: "venue".into(), account: "account".into(), instrument: "pair".into(),
                settlement_currency: "USDC".into(), reference_market: None,
                rules_version: 1, model_version: 1, mandate_version: 1,
            },
            limits: LimitRules {
                symbol: "pair".into(), version: 1,
                units: Units { price_decimals: 0, quantity_decimals: 0, tick: 1, lot: 1 },
                min_price: 1, max_price: 0, min_quantity: 1, max_quantity: 10,
                min_notional_product_atoms: 0,
            },
            market_limits: None,
            multiplier_numerator: 1, multiplier_denominator: 1, money_decimals: 2,
            capabilities: Capabilities {
                post_only: true, cancel: true, amend_loses_priority: true,
                reduce_only_limit: true, reduce_only_market: true,
            },
            account_policy: AccountPolicy {
                leverage: 1, margin_mode: MarginMode::Isolated,
                position_mode: PositionMode::OneWay, auto_add_margin: false,
            },
            maintenance: vec![crate::risk::Bracket {
                floor: 0, cap: i128::MAX, rate_numerator: 0, rate_denominator: 1, cumulative: 0,
            }],
            exit_reserve_numerator: 0, exit_reserve_denominator: 1, price_band: None,
            fee_schedule: Some(FeeSchedule {
                venue: "venue".into(), instrument: "pair".into(), account: "account".into(),
                source: "test".into(), version: 1, effective_ms: 1, expires_ms: None,
                maker_fee_millibp: 10_000, taker_fee_millibp: 10_000,
                fee_currency: "USDC".into(), eligible: true, rounding_scale: 2,
            }),
        }
    }

    #[test]
    fn maker_execution_and_bbo_jumps_use_event_order_with_a_fixed_mark() {
        let contract = test_contract();
        let opening_time = 1_000_000;
        let end_time = opening_time + 2;
        let mark = crate::facts::OfficialMark::from_venue(100, 0, 0, opening_time).unwrap();
        let economics = PathEconomics {
            contract: &contract,
            maker_fee: MakerFee::new(&contract, opening_time).unwrap(),
            requests_at_cut: 0,
            constraints: &test_constraints(),
            unresolved_tail: &|_, _| Err("unexpected unidentified path".into()),
        };
        let initial = State {
            time: opening_time,
            economic_bbo_atoms: Some([100, 101]),
            official_mark_exact_atoms: Some(mark.exact_atoms().unwrap()),
            orders: [start().orders[0], None],
            ..start()
        };
        let execute = Change::Execution { side: 0, key: OrderKey { id: 1, generation: 1 }, price_atoms: 100, lots: 1 };
        let price_step = Change::EconomicBbo(Some([101, 102]));
        let value = |first_event, second_event| {
            let mut work = usize::MAX;
            let law = economic_review_from(
                [(initial, ConditionalMass::from_estimate(1.0, Interval::point(1.0)).unwrap())],
                end_time,
                ReviewBoundary { scheduled_ns: end_time },
                |state, _, _, _| {
                    let changes = if state.time == opening_time {
                        vec![first_event, second_event]
                    } else {
                        Vec::new()
                    };
                    Ok(vec![Event { mass: 1.0, time: state.time + 1, market: 0, changes }.into()])
                },
                &economics,
                &mut work,
            ).unwrap();
            assert!(law.states.keys().all(|state| state.inventory == 1 && state.settled()));
            law.economics().unwrap().clone()
        };
        let fill_then_jump = value(execute, price_step);
        let jump_then_fill = value(price_step, execute);

        // At the fixed Mark, the one unit filled at 100 pays only its 0.10 fee.
        // The final X is 101.5, so the economic profit differs by Φ_H = 1.5.
        assert!(fill_then_jump.profit.contains(1.4));
        assert!(jump_then_fill.profit.contains(1.4));
        assert!(fill_then_jump.running_risk.contains(1.0));
        assert_eq!(jump_then_fill.running_risk, Interval::point(0.0));
    }

    #[test]
    fn refinement_expands_the_widest_unread_suffix_first() {
        let contract = test_contract();
        let opening_time = 1_000_000;
        let end_time = opening_time + 1;
        let mark = crate::facts::OfficialMark::from_venue(100, 0, 0, opening_time).unwrap();
        // One unread state has a wide suffix, the other a narrow one.
        let tail = |state: &State, _: UnresolvedPath| -> Result<ValueVector> {
            let width = if state.economic_bbo_atoms == Some([100, 101]) { 10.0 } else { 0.1 };
            let mut value = ValueVector::zero();
            value.profit = Interval::new(-width, width)?;
            Ok(value)
        };
        let economics = PathEconomics {
            contract: &contract,
            maker_fee: MakerFee::new(&contract, opening_time).unwrap(),
            requests_at_cut: 0,
            constraints: &test_constraints(),
            unresolved_tail: &tail,
        };
        let held = |bid| State {
            time: opening_time,
            economic_bbo_atoms: Some([bid, 101]),
            official_mark_exact_atoms: Some(mark.exact_atoms().unwrap()),
            orders: [None; 2],
            inventory: 1,
            ..start()
        };
        let half = || ConditionalMass::from_estimate(0.5, Interval::point(0.5)).unwrap();
        let mut found = false;
        for budget in 0..10_000usize {
            let mut work = budget;
            let law = economic_review_from(
                [(held(99), half()), (held(100), half())],
                end_time,
                ReviewBoundary { scheduled_ns: end_time },
                |state, _, _, _| Ok(vec![Event { mass: 1.0, time: state.time + 1, market: 0, changes: Vec::new() }.into()]),
                &economics,
                &mut work,
            ).unwrap();
            // The first budget that reads one of the two states reads the
            // wide one and leaves only the narrow suffix unread.
            if law.unresolved_probability.upper > 0.0 && law.unresolved_probability.upper < 0.75 {
                let profit = law.economics().unwrap().profit;
                assert!(profit.upper - profit.lower < 0.2, "{profit:?}");
                found = true;
                break;
            }
        }
        assert!(found);
    }

    #[test]
    fn reference_successors_require_complete_mass_at_the_shared_boundary() {
        let time = 50;
        let state = State { time, ..start() };
        let cell = (state, StopReason::Review, [time; 2]);
        let mut law = TerminalLaw {
            stopping: Stopping {
                operating_end_ns: 100,
                boundary: ReviewBoundary { scheduled_ns: time },
            },
            opening: None,
            states: BTreeMap::new(),
            unresolved_probability: Interval::point(0.0),
            economics: Some(ValueVector::zero()),
            economic_masses: EconomicMasses::Materialized(BTreeMap::from([
                (cell, Interval::point(1.0)),
            ])),
        };
        let mut work = 100;
        assert_eq!(
            law.reference_successors(time, &mut work).unwrap(),
            BTreeMap::from([(state, Interval::point(1.0))]),
        );
        assert!(law.reference_successors(time - 1, &mut work).is_err());
        law.economic_masses = EconomicMasses::Materialized(BTreeMap::from([
            (cell, Interval::point(0.75)),
        ]));
        assert!(law.reference_successors(time, &mut work).is_err());
        law.unresolved_probability = Interval::point(0.25);
        assert_eq!(
            law.reference_successors(time, &mut work).err().unwrap().to_string(),
            "Unknown: reference row has unresolved successor probability",
        );
    }

    #[test]
    fn partial_fill_before_command_effect_changes_the_same_time_value() {
        let old = Order {
            key: OrderKey { id: 1, generation: 1 },
            price_ticks: 100,
            ahead: 1,
            remaining: 3,
        };
        let replacement = Order {
            key: OrderKey { id: 1, generation: 2 },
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
                    CommandKind::Amend { previous_generation: old.key.generation }
                },
                key: if matches!(effect, Effect::Cancel) {
                    old.key
                } else {
                    replacement.key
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
            key: OrderKey { id: 1, generation: 2 },
            replacement: None,
        });
        let replacement = Order { key: OrderKey { id: 1, generation: 2 }, price_ticks: 101, ahead: 1, remaining: 1 };
        state.apply([state.time; 2], Change::Apply {
            side: 0, command: 7, effect: Effect::Replace(replacement),
        }).unwrap();
        state.apply([state.time; 2], Change::RemoveAhead { side: 0, price_ticks: 100, lots: 1 }).unwrap();
        let fill = state.apply([state.time; 2], Change::Serve { side: 0, price_ticks: 100, lots: 2 }).unwrap();
        assert!(fill.is_none());
        assert_eq!(state.orders[0], Some(replacement));
        let fill = state.apply([state.time; 2], Change::Serve { side: 0, price_ticks: 101, lots: 2 })
            .unwrap().unwrap();
        assert_eq!((fill.key, fill.price_ticks, fill.lots), (replacement.key, 101, 1));
        assert!(state.awaiting_receipt[0].is_some());
    }

    #[test]
    fn amendment_requires_the_exact_original_generation() {
        let mut state = start();
        let original = OrderKey { id: 1, generation: 1 };
        let amended = OrderKey { id: 1, generation: 3 };
        state.orders = [Some(Order { key: original, price_ticks: 100, ahead: 0, remaining: 1 }), None];
        state.pending[0] = Some(PendingCommand {
            id: 7,
            kind: CommandKind::Amend { previous_generation: 2 },
            key: amended,
            replacement: None,
        });
        let effect = Change::Resolve {
            side: 0,
            command: 7,
            effect: Effect::Replace(Order { key: amended, price_ticks: 102, ahead: 0, remaining: 1 }),
        };
        let before = state;
        assert!(state.apply([state.time; 2], effect).is_err());
        assert_eq!(state, before);

        let mut budget = usize::MAX;
        assert!(propagate(state, 1, |_| unreachable!(), &mut budget)
            .is_err());

        state.pending[0].as_mut().unwrap().kind = CommandKind::Amend { previous_generation: 1 };
        state.apply([state.time; 2], Change::ServeGeneration { side: 0, key: original, lots: 1 }).unwrap();
        let filled = state;
        assert!(state.apply([state.time; 2], effect).is_err());
        assert_eq!(state, filled);
        state.apply([state.time; 2], Change::Resolve { side: 0, command: 7, effect: Effect::Reject }).unwrap();
        // A rejection carries no executed quantity: the fill stays
        // unreported until its own report.
        assert!(!state.settled() && state.unreported[0].is_some_and(|unreported| unreported.lots == 1));
        state.apply([state.time; 2], Change::Report { side: 0 }).unwrap();
        assert!(state.settled());
        assert_eq!(state.inventory, 1);
    }

    #[test]
    fn applied_post_and_amend_can_resume_while_waiting_for_receipt() {
        for kind in [CommandKind::Post, CommandKind::Amend { previous_generation: 1 }] {
            let mut state = start();
            let key = OrderKey { id: 1, generation: 2 };
            state.orders = [Some(Order { key, price_ticks: 101, ahead: 0, remaining: 1 }), None];
            state.pending[0] = Some(PendingCommand { id: 7, kind, key, replacement: None });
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
                        Change::ServeGeneration { side: 0, key, lots: 1 },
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

    #[test]
    fn nested_fill_tails_read_the_valued_stopping_cells() {
        let contract = test_contract();
        let opening_time = 1_000_000;
        let end_time = opening_time + 2;
        let mark = crate::facts::OfficialMark::from_venue(100, 0, 0, opening_time).unwrap();
        let economics = PathEconomics {
            contract: &contract,
            maker_fee: MakerFee::new(&contract, opening_time).unwrap(),
            requests_at_cut: 0,
            constraints: &test_constraints(),
            unresolved_tail: &|_, _| Err("unexpected unidentified path".into()),
        };
        let mut order = start().orders[0].unwrap();
        order.remaining = 2;
        let initial = State {
            time: opening_time,
            economic_bbo_atoms: Some([100, 101]),
            official_mark_exact_atoms: Some(mark.exact_atoms().unwrap()),
            orders: [Some(order), None],
            ..start()
        };
        let execute = Change::Execution { side: 0, key: OrderKey { id: 1, generation: 1 }, price_atoms: 100, lots: 1 };
        let mut work = usize::MAX;
        let law = economic_review_from(
            [(initial, ConditionalMass::from_estimate(1.0, Interval::point(1.0)).unwrap())],
            end_time,
            ReviewBoundary { scheduled_ns: end_time },
            |state, _, _, _| Ok(if state.time == opening_time {
                vec![
                    Event { mass: 0.5, time: state.time + 1, market: 0, changes: vec![execute, Change::EconomicBbo(Some([101, 102]))] }.into(),
                    Event { mass: 0.5, time: state.time + 1, market: 0, changes: Vec::new() }.into(),
                ]
            } else {
                vec![Event { mass: 1.0, time: state.time + 1, market: 0, changes: Vec::new() }.into()]
            }),
            &economics,
            &mut work,
        ).unwrap();
        let tails = law.economic_fill_tails([2, 1], [150, 250], &mut work).unwrap();
        assert!(tails.tail[0][0].contains(0.5) && tails.tail[0][1] == Interval::point(0.0));
        // X moves from 100.5 to 101.5 on the filled branch only.
        assert!(tails.price[0][0].contains(0.5));
        assert!(tails.joint[0][0].contains(1.0) && tails.joint[1][0].contains(0.5));
        assert_eq!(tails.joint[1][1], Interval::point(0.0));
        let [ef, ef2, efx] = tails.moments(0, 2).unwrap();
        assert!(ef.contains(0.5) && ef2.contains(0.5) && efx.contains(0.5));
        assert_eq!(tails.cross_moment([2, 1]).unwrap(), Interval::point(0.0));
    }

    /// A protective reduction prices the swept cost and the official taker
    /// fee at the expected average price, and moves the position toward
    /// zero only. One price atom times one quantity atom is 1 USDC here.
    /// X = 101 (BBO 100/102): selling 2 lots at 3 ticks of summed cost
    /// averages 99.5, slippage 3; the 0.1% taker fee of a lot at 99 or 100
    /// is 0.099 or 0.100 rounded to the cent, so 2 lots pay [0.18, 0.20].
    #[test]
    fn protective_reduction_prices_the_sweep_and_reduces_only() {
        let contract = test_contract();
        let pricing = EventPricing {
            contract: &contract,
            maker_fee: MakerFee::new(&contract, 1_000_000).unwrap(),
            taker_fee: Some(MakerFee::taker(&contract, 1_000_000).unwrap()),
        };
        let x = Some(EconomicPrice::from_bbo_atoms(100, 102).unwrap());
        let (profit, cash) = pricing.taker_reduction(x, 1, 2, 3.0).unwrap();
        assert!((profit.upper + 3.18).abs() < 1e-9 && (profit.lower + 3.20).abs() < 1e-9, "{profit:?}");
        assert!((cash.upper - 198.82).abs() < 1e-9 && (cash.lower - 198.80).abs() < 1e-9, "{cash:?}");
        // Buying back 1 lot of a short at 0.5 tick above X: 101.5, fee
        // 0.101 or 0.102 rounded to [0.10, 0.11].
        let (profit, cash) = pricing.taker_reduction(x, 0, 1, 0.5).unwrap();
        assert!((profit.upper + 0.60).abs() < 1e-9 && (profit.lower + 0.61).abs() < 1e-9, "{profit:?}");
        assert!((cash.upper + 101.60).abs() < 1e-9 && (cash.lower + 101.61).abs() < 1e-9, "{cash:?}");
        // Nothing swept: no reward. Ordinary segments have no taker schedule.
        assert_eq!(pricing.taker_reduction(x, 1, 0, 0.0).unwrap().0, Interval::point(0.0));
        let ordinary = EventPricing { taker_fee: None, ..pricing };
        assert!(ordinary.taker_reduction(x, 1, 1, 0.0).unwrap_err().to_string().starts_with("Unknown"));

        let reduce = |lots| PendingCommand {
            id: 9, kind: CommandKind::Reduce, key: OrderKey { id: 9, generation: 0 },
            replacement: Some(RequestedOrder { price_ticks: 0, lots }),
        };
        let mut state = State { inventory: 3, orders: [None; 2], ..start() };
        state.apply([state.time; 2], Change::Send { side: 1, command: reduce(2) }).unwrap();
        // More than requested, or past flat, is refused.
        assert!(state.clone().apply([state.time; 2], Change::Reduction { side: 1, command: 9, filled_lots: 3, cost_ticks: 0.0 }).is_err());
        state.apply([state.time; 2], Change::Reduction { side: 1, command: 9, filled_lots: 1, cost_ticks: 0.5 }).unwrap();
        assert_eq!((state.inventory, state.pending[1]), (2, None));
        // A buy reduction of a long position would increase it.
        state.apply([state.time; 2], Change::Send { side: 0, command: reduce(1) }).unwrap();
        assert!(state.apply([state.time; 2], Change::Reduction { side: 0, command: 9, filled_lots: 1, cost_ticks: 0.0 }).is_err());
    }
}
