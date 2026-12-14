//! The private state transitions of one joint mark (final design §3 FIFO
//! and commands, §4.3): orders with their queue ahead, commands in flight,
//! waiting and awaiting their receipt, unreported fills and inventory,
//! changed in the real order of a mark's changes; and the economic pricing
//! of those changes (X moves of the held position, Maker executions at the
//! venue fee, the authorized protective reduction, capital time). The
//! generator (`generator`) applies them per canonical state; no event
//! tree or path is expanded here.
use crate::Result;
use crate::contracts::Contract;
use crate::joint::control::OrderKey;
use crate::control::{
    interval::Interval,
    reward::{
        CAPITAL_SECONDS, EconomicPrice, MakerFee, ValueVector, capital_money_seconds, economic_execution,
        economic_margin_atoms, economic_opening_order_reserve_atoms,
        execution_cash,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Order {
    pub key: OrderKey,
    pub price_ticks: i64,
    pub ahead: u64,
    pub remaining: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct State {
    /// Index of the full public conditioning state, including the book and
    /// Hawkes memory. Interning may share only identical conditional laws.
    pub market: usize,
    pub economic_bbo_atoms: Option<[i64; 2]>,
    /// External displayed whole lots at the best bid and ask (own displayed
    /// quantity excluded; final design §3–§4: the visible same-price queue
    /// a new generation joins). None where the state does not track it.
    pub touch_lots: [Option<u64>; 2],
    /// The displayed level at the side's own price while that price is
    /// behind the best (final design §3 FIFO): the price of the working
    /// order, else of the in-flight or held replacement, and the external
    /// lots displayed there. None where that price is the best (tracked by
    /// `touch_lots`), better than it, or not tracked.
    pub own_level: [Option<OwnLevel>; 2],
    pub official_mark_exact_atoms: Option<i128>,
    /// Forecast updates round upward to a half atom. Account cuts do not.
    pub rounded_mark: bool,
    /// Isolated position equity minus q times the Official Mark, in
    /// settlement atoms. Price changes therefore never compound rounding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolated_basis: Option<[i128; 2]>,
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
    /// The Trader's observable policy memory of each side (final design
    /// §4.1; maintainer decision of 2026-12-09): the order it sees working
    /// there and the running minimum of the external lots it has seen
    /// displayed at that order's price since the order joined, an upper
    /// bound on the lots ahead of it (the Core's `same_level_ahead_lots`).
    /// A deterministic function of the observed history, never of the
    /// latent queue; set at the cut (`pipeline::core_cut_state`) and moved
    /// only at observed events (`generator::Observable::observe`).
    pub ahead_bound: [Option<(OrderKey, u64)>; 2],
    /// The Trader's known remainder of each side's order (the Core ledger's
    /// remainder): what it last saw of the order, less the fills reported
    /// since, also while a Cancel or Amend on it is in flight and the order
    /// itself is not shown. Set at the cut, moved only at observed events
    /// (`generator::Observable::observe`); it sizes the disposal exactly as
    /// Core's `exit_reduce` does.
    pub seen_remaining: [Option<(OrderKey, u64)>; 2],
    /// The protective reduction in flight (final design §5.2), in its own
    /// slot: Core sends it while a same-side Cancel is still in flight (its
    /// cancels skip orders with a command pending, and the reduction's size
    /// is the position less the same-side quantity that can still execute),
    /// so it never waits for the side's command slot.
    pub reduce: Option<InFlightReduce>,
    /// Bid and ask fills since the cut; a model state keeps only the
    /// counted fills of a counting extension's target (`ModelState::normalized`).
    pub fills: [u64; 2],
    pub inventory: i64,
}

/// A displayed level behind the best: its price and external whole lots.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OwnLevel {
    pub price_ticks: i64,
    pub lots: u64,
}

/// The order as the Trader last saw it and the lots of that order (any of
/// its generations) filled since, unreported; and the lots of those fills
/// netted from the requested size of an Amend in flight (`netted[0]`) or
/// held (`netted[1]`) for the order — physical, but not yet known to the
/// Trader, who still sees the size it requested.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Unreported {
    pub view: Order,
    pub lots: u64,
    pub netted: [u64; 2],
}

/// A protective reduction in flight: its order side (0 buys, 1 sells), the
/// command, the phase of its answer clock (the new-order law, latent), and
/// the lots it executed whose report has not arrived (None: unanswered).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InFlightReduce {
    pub side: usize,
    pub command: PendingCommand,
    pub phase: u8,
    pub executed: Option<u64>,
}

/// The command identity and the generation whose venue outcome is expected.
/// For Amend, generation is the proposed replacement; the command kind
/// also keeps the exact generation it targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PendingCommand {
    pub id: u64,
    pub kind: CommandKind,
    pub key: OrderKey,
    /// Requested limit and remaining lots, net of fills of the old generation.
    pub replacement: Option<RequestedOrder>,
}

/// A command the Core holds unsent (Waiting: prepared, not yet admitted
/// by its gate): a responsibility to send, not a venue obligation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeferredCommand {
    pub command: PendingCommand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RequestedOrder {
    pub price_ticks: i64,
    pub lots: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AwaitingReceipt {
    pub outcome: CommandOutcome,
    pub outcome_support_ns: [u64; 2],
}

#[derive(Clone, Copy)]
pub(crate) struct Fill {
    pub side: usize,
    pub key: OrderKey,
    pub price_ticks: i64,
    pub lots: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
pub(crate) enum Change {
    /// Send one economic command and retain its intent until the receipt.
    Send { side: usize, command: PendingCommand },
    /// A held intent that can no longer become a venue order (a Maker
    /// intent released at or after the operating end).
    Abandon { side: usize, command: u64 },
    /// Economic BBO successor. None retains the absence of identified X.
    EconomicBbo(Option<[i64; 2]>),
    /// Native-precision Official Mark in identified event order.
    OfficialMark { exact_atoms: i128 },
    /// The external displayed lots of one side's best level: set (a new
    /// level after a touch change), added to, or removed from (lots that
    /// left without a trade or were served at the touch, external part).
    LevelSet { side: usize, lots: u64 },
    /// The private report of a side's unreported fills arrives.
    Report { side: usize },
    LevelAdd { side: usize, lots: u64 },
    LevelRemove { side: usize, lots: u64 },
    /// The displayed level at the side's own price behind the best: set
    /// (tracked from the level it was, or untracked when that price
    /// becomes the best), added to or removed from.
    OwnLevelSet { side: usize, level: Option<OwnLevel> },
    OwnLevelAdd { side: usize, lots: u64 },
    OwnLevelRemove { side: usize, lots: u64 },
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
    /// The receipt of a command whose effect is already applied (its
    /// outcome is known; `AwaitingReceipt`).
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
    /// summed over the filled lots (`DisposalDepthLaw::sweep`, a point; a
    /// touch-limit IOC past an improved best, an enclosure of the prices it
    /// can have reached, `terminal::touch_limit_fill`); the rest
    /// expired. With nothing filled the command resolves; an execution stays in flight, unreported, until its
    /// Receipt.
    Reduction {
        side: usize,
        command: u64,
        filled_lots: u64,
        cost_ticks: Interval,
    },
    /// The in-flight reduction's answer clock ages into `phase` (latent).
    ReducePhase { phase: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, PartialOrd)]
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


/// One service episode of exactly `served` lots against a latent queue of
/// `ahead` lots and an order of `remaining` lots, by the one FIFO primitive
/// of the Trader's filter (`execution::QueueBelief::serve_outcomes` on the
/// point belief): the own fill and the queue ahead after it.
pub(crate) fn served_point(ahead: u64, served: u64, remaining: u64) -> Result<(u64, u64)> {
    let lots = |value: u64| i64::try_from(value).map_err(|_| "queue lots overflow");
    let outcomes = crate::control::execution::QueueBelief::point(lots(ahead)?)
        .serve_outcomes(&[(lots(served)?, 1.0)], lots(remaining)?)?;
    let [(fill, _, after)] = outcomes.as_slice() else {
        return Err("a point service has one outcome".into());
    };
    let [(after, _)] = after.atoms() else {
        return Err("a point service leaves a point queue".into());
    };
    Ok((u64::try_from(*fill).map_err(|_| "negative fill")?, u64::try_from(*after).map_err(|_| "negative queue")?))
}

/// The removal of one displayed lot of a level with `ahead` latent lots
/// ahead of the own order and `behind` behind it, by the one FIFO removal
/// primitive (`execution::QueueBelief::remove` of one lot among the
/// population L = ahead + behind, odds ω, B_a = L − a): the probabilities
/// that the lot came from ahead and from behind.
pub(crate) fn lot_removal_split(ahead: u64, behind: u64, odds: f64) -> Result<(f64, f64)> {
    let lots = |value: u64| i64::try_from(value).map_err(|_| "queue lots overflow");
    let population = lots(ahead.checked_add(behind).ok_or("queue level overflow")?)?;
    if population == 0 {
        return Err("a removal from an empty level".into());
    }
    let mut belief = crate::control::execution::QueueBelief::point(lots(ahead)?);
    let (from_ahead, _) = belief.remove(1, population, odds)?;
    if !(0.0..=1.0).contains(&from_ahead) {
        return Err("queue removal split is not a probability".into());
    }
    Ok((from_ahead, 1.0 - from_ahead))
}

/// A whole-tick translation of every absolute price coordinate (A1.1: the
/// relative price structure and its absolute anchor). `ticks` moves order
/// prices; BBO atoms move by ticks·tick_atoms and the Official Mark by the
/// same price in its native exact atoms. Every other coordinate (queues,
/// lots, phases, times, inventory) is not a price and is kept.
/// A protective reduction's price 0 is the market sweep, not a price, and
/// is kept.
#[derive(Clone, Copy, Debug)]
pub(crate) struct PriceShift {
    pub ticks: i64,
    pub tick_atoms: i64,
}

impl PriceShift {
    fn price(self, ticks: i64) -> Result<i64> {
        ticks.checked_add(self.ticks).ok_or_else(|| "price translation overflow".into())
    }

    fn atoms(self, atoms: i64) -> Result<i64> {
        self.ticks.checked_mul(self.tick_atoms).and_then(|shift| atoms.checked_add(shift))
            .ok_or_else(|| "price translation overflow".into())
    }

    fn mark(self, exact: i128) -> Result<i128> {
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        i128::from(self.ticks).checked_mul(i128::from(self.tick_atoms)).and_then(|shift| shift.checked_mul(scale))
            .and_then(|shift| exact.checked_add(shift)).ok_or_else(|| "Mark translation overflow".into())
    }

    fn order(self, order: Order) -> Result<Order> {
        Ok(Order { price_ticks: self.price(order.price_ticks)?, ..order })
    }

    fn command(self, command: PendingCommand) -> Result<PendingCommand> {
        let replacement = match command.replacement {
            Some(order) if command.kind == CommandKind::Reduce && order.price_ticks == 0 => Some(order),
            Some(order) => Some(RequestedOrder { price_ticks: self.price(order.price_ticks)?, ..order }),
            None => None,
        };
        Ok(PendingCommand { replacement, ..command })
    }

    fn level(self, level: OwnLevel) -> Result<OwnLevel> {
        Ok(OwnLevel { price_ticks: self.price(level.price_ticks)?, ..level })
    }

    /// The state with every price translated. Every field is named, so a
    /// new coordinate must state whether it is a price.
    pub(crate) fn state(self, core: State, contract: &Contract) -> Result<State> {
        let unit = if core.isolated_basis.is_some() {
            i128::from(contract.units().lot).checked_mul(contract.notional_multiplier()?)
                .ok_or("isolated lot scale overflow")?
        } else { 0 };
        self.state_in_units(core, unit)
    }

    pub(crate) fn state_in_units(self, core: State, lot_unit: i128) -> Result<State> {
        let State {
            market, economic_bbo_atoms, touch_lots, own_level, official_mark_exact_atoms, rounded_mark,
            isolated_basis, time, orders, pending, deferred, awaiting_receipt, sent_ns, unreported,
            ahead_bound, seen_remaining, reduce, fills, inventory,
        } = core;
        // K = E_iso − q M. Under M → M + d use K → K − q d.
        // All terms are exact settlement atoms. The inverse shift restores
        // both endpoints, including for short inventory and fractional Mark.
        let isolated_basis = if let Some([low, high]) = isolated_basis {
            let delta = i128::from(self.ticks).checked_mul(i128::from(self.tick_atoms))
                .and_then(|v| v.checked_mul(i128::from(inventory)))
                .and_then(|v| v.checked_mul(lot_unit))
                .ok_or("isolated price translation overflow")?;
            Some([low.checked_sub(delta).ok_or("isolated lower basis overflow")?,
                  high.checked_sub(delta).ok_or("isolated upper basis overflow")?])
        } else { None };
        let both = |pair: [Option<Order>; 2]| -> Result<[Option<Order>; 2]> {
            Ok([pair[0].map(|o| self.order(o)).transpose()?, pair[1].map(|o| self.order(o)).transpose()?])
        };
        let commands = |pair: [Option<PendingCommand>; 2]| -> Result<[Option<PendingCommand>; 2]> {
            Ok([pair[0].map(|c| self.command(c)).transpose()?, pair[1].map(|c| self.command(c)).transpose()?])
        };
        Ok(State {
            market,
            economic_bbo_atoms: economic_bbo_atoms.map(|[bid, ask]| Ok::<_, String>([self.atoms(bid)?, self.atoms(ask)?])).transpose()?,
            touch_lots,
            own_level: [own_level[0].map(|l| self.level(l)).transpose()?, own_level[1].map(|l| self.level(l)).transpose()?],
            official_mark_exact_atoms: official_mark_exact_atoms.map(|mark| self.mark(mark)).transpose()?,
            rounded_mark,
            isolated_basis,
            time,
            orders: both(orders)?,
            pending: commands(pending)?,
            deferred: {
                let held = commands(deferred.map(|d| d.map(|d| d.command)))?;
                [held[0].map(|command| DeferredCommand { command }), held[1].map(|command| DeferredCommand { command })]
            },
            awaiting_receipt,
            sent_ns,
            unreported: [
                unreported[0].map(|u| Ok::<_, String>(Unreported { view: self.order(u.view)?, ..u })).transpose()?,
                unreported[1].map(|u| Ok::<_, String>(Unreported { view: self.order(u.view)?, ..u })).transpose()?,
            ],
            ahead_bound,
            seen_remaining,
            reduce: reduce.map(|r| Ok::<_, String>(InFlightReduce { command: self.command(r.command)?, ..r })).transpose()?,
            fills,
            inventory,
        })
    }

    /// One mark change with every price translated; every variant is
    /// named. A reduction's cost is relative to the mid and is kept.
    pub(crate) fn change(self, change: Change) -> Result<Change> {
        Ok(match change {
            Change::Send { side, command } => Change::Send { side, command: self.command(command)? },
            Change::Abandon { side, command } => Change::Abandon { side, command },
            Change::EconomicBbo(bbo) => Change::EconomicBbo(
                bbo.map(|[bid, ask]| Ok::<_, String>([self.atoms(bid)?, self.atoms(ask)?])).transpose()?),
            Change::OfficialMark { exact_atoms } => Change::OfficialMark { exact_atoms: self.mark(exact_atoms)? },
            Change::LevelSet { side, lots } => Change::LevelSet { side, lots },
            Change::Report { side } => Change::Report { side },
            Change::LevelAdd { side, lots } => Change::LevelAdd { side, lots },
            Change::LevelRemove { side, lots } => Change::LevelRemove { side, lots },
            Change::OwnLevelSet { side, level } => Change::OwnLevelSet { side, level: level.map(|l| self.level(l)).transpose()? },
            Change::OwnLevelAdd { side, lots } => Change::OwnLevelAdd { side, lots },
            Change::OwnLevelRemove { side, lots } => Change::OwnLevelRemove { side, lots },
            Change::RemoveAhead { side, price_ticks, lots } => Change::RemoveAhead { side, price_ticks: self.price(price_ticks)?, lots },
            Change::Serve { side, price_ticks, lots } => Change::Serve { side, price_ticks: self.price(price_ticks)?, lots },
            Change::Receipt { side, command } => Change::Receipt { side, command },
            Change::Resolve { side, command, effect } => Change::Resolve { side, command, effect: match effect {
                Effect::Reject => Effect::Reject,
                Effect::Cancel => Effect::Cancel,
                Effect::Replace(order) => Effect::Replace(self.order(order)?),
            } },
            Change::Reduction { side, command, filled_lots, cost_ticks } => Change::Reduction { side, command, filled_lots, cost_ticks },
            Change::ReducePhase { phase } => Change::ReducePhase { phase },
        })
    }
}

impl State {
    /// Apply one change outside a propagation, for successor producers
    /// that need the private coordinates a change leaves.
    pub(crate) fn apply_change(&mut self, time_support: [u64; 2], change: Change) -> Result<Option<Fill>> {
        self.apply(time_support, change)
    }



    /// Two-sided remaining-fill potential (final plan §3.2): with R_b, R_a
    /// the committed lots and q the signed inventory,
    /// P_b = max(R_b, R_a − q, 0) and P_a = max(R_a, R_b + q, 0) bound the
    /// cumulative future buys and sells of an ordinary reference path. A
    /// fill f_b, f_a gives q' = q + f_b − f_a, R' = R − f, so P' = P − f;
    /// cancels never raise P and an absorbing order within the safe
    /// reduction leaves it unchanged. Liquidation, ADL and protective
    /// reduction are not ordinary fills and are certified separately.
    pub(crate) fn commitment_potential(&self) -> Result<[u64; 2]> {
        let [bid, ask] = self.committed_lots()?;
        let (bid, ask, q) = (i128::from(bid), i128::from(ask), i128::from(self.inventory));
        let to = |v: i128| u64::try_from(v).map_err(|_| "commitment potential overflow".to_string());
        Ok([to(bid.max(ask - q).max(0))?, to(ask.max(bid + q).max(0))?])
    }

    pub(crate) fn committed_lots(&self) -> Result<[u64; 2]> {
        let mut result = [0u64; 2];
        for (side, total) in result.iter_mut().enumerate() {
            // Each identity can execute only its remaining quantity.
            // An amend races the old generation, whose fills are deducted
            // from the replacement in Serve. Distinct posts can overlap.
            let mut legs = [None; 3];
            legs[0] = self.orders[side].map(|order| (order.key, order.remaining));
            let pending = self.pending[side].filter(|_| self.awaiting_receipt[side].is_none());
            let waiting = self.deferred[side].map(|intent| intent.command);
            for (index, command) in [pending, waiting].into_iter().enumerate() {
                let Some(command) = command else { continue };
                let target = match command.kind {
                    CommandKind::Post => command.key,
                    CommandKind::Amend { previous_generation } =>
                        OrderKey { id: command.key.id, generation: previous_generation },
                    CommandKind::Cancel | CommandKind::Reduce => continue,
                };
                let lots = command.replacement.ok_or("missing committed order quantity")?.lots;
                if let Some((_, held)) = legs.iter_mut().flatten().find(|(key, _)| *key == target) {
                    *held = (*held).max(lots);
                } else if command.kind == CommandKind::Post {
                    legs[index + 1] = Some((target, lots));
                }
            }
            for (_, lots) in legs.into_iter().flatten() {
                *total = total.checked_add(lots).ok_or("committed lots overflow")?;
            }
        }
        Ok(result)
    }

    /// Cash charged to the account may come from the free wallet or
    /// isolated collateral. This envelope affects the trigger only. The
    /// self-financing reward always books the actual cash exactly once.
    pub(crate) fn collateral_cash(&mut self, contract: &crate::contracts::Contract, cash: Interval) -> Result<()> {
        if self.inventory == 0 { return Ok(()); }
        let Some(mut basis) = self.isolated_basis else { return Ok(()) };
        let atoms = cash.mul(Interval::from_integer(10_i128.pow(contract.money_decimals.into())))?;
        if atoms.lower <= i128::MIN as f64 || atoms.upper >= i128::MAX as f64 {
            return Err("isolated cash overflow".into());
        }
        basis[0] = basis[0].checked_add(atoms.lower.floor().min(0.0) as i128).ok_or("isolated debit overflow")?;
        basis[1] = basis[1].checked_add(atoms.upper.ceil().max(0.0) as i128).ok_or("isolated credit overflow")?;
        self.isolated_basis = Some(basis);
        Ok(())
    }

    /// Move the isolated margin coordinate on a venue fill. An increase
    /// posts initial margin at the account leverage; principal paid for
    /// the position is subtracted from the basis, not from total wealth.
    /// A reduction releases the corresponding fraction of the position.
    pub(crate) fn collateral_fill(
        &mut self, contract: &crate::contracts::Contract, old: i64, price: i64, fee: Interval,
    ) -> Result<()> {
        let Some(mut basis) = self.isolated_basis else { return Ok(()) };
        let new = self.inventory;
        if new == 0 {
            self.isolated_basis = Some([0; 2]);
            return Ok(());
        }
        let retained = if old.signum() == new.signum() {
            new.unsigned_abs().min(old.unsigned_abs())
        } else { 0 };
        if retained == 0 {
            basis = [0; 2];
        } else if retained < old.unsigned_abs() {
            for (i, endpoint) in basis.iter_mut().enumerate() {
                let product = endpoint.checked_mul(i128::from(retained)).ok_or("partial isolated basis overflow")?;
                let divisor = i128::from(old.unsigned_abs());
                *endpoint = product.div_euclid(divisor) + i128::from(i == 1 && product.rem_euclid(divisor) != 0);
            }
        }
        let opened = new.unsigned_abs() - retained;
        if opened > 0 {
            let atoms = i64::try_from(opened).ok().and_then(|lots| lots.checked_mul(contract.units().lot))
                .ok_or("isolated opening quantity overflow")?;
            let principal = contract.notional(price, atoms)?;
            let leverage = i128::from(contract.account_policy.leverage);
            if leverage <= 0 { return Err("invalid isolated leverage".into()); }
            for (i, endpoint) in basis.iter_mut().enumerate() {
                let margin = principal / leverage + i128::from(i == 1 && principal % leverage != 0);
                *endpoint = endpoint.checked_sub(principal * i128::from(new.signum()))
                    .and_then(|v| v.checked_add(margin)).ok_or("isolated opening basis overflow")?;
            }
        }
        // Only the protective reduction (price sentinel 0) uses the
        // uncalibrated taker schedule. If its quantum is a whole number
        // of money atoms, intersect the outward fee enclosure with that
        // lattice before charging collateral. Maker residuals and finer
        // schedules must retain the continuous envelope.
        if price == 0 && retained == new.unsigned_abs()
            && contract.fee_schedule.as_ref().is_some_and(|s| s.rounding_scale <= contract.money_decimals)
        {
            let atoms = fee.mul(Interval::from_integer(10_i128.pow(contract.money_decimals.into())))?;
            if atoms.lower.ceil() > atoms.upper.floor() || atoms.lower.ceil() < 0.0
                || atoms.upper >= i128::MAX as f64 {
                return Err("Unknown: invalid protective fee lattice".into());
            }
            basis[0] = basis[0].checked_sub(atoms.upper.floor() as i128).ok_or("isolated debit overflow")?;
            self.isolated_basis = Some(basis);
            return Ok(());
        }
        self.isolated_basis = Some(basis);
        self.collateral_cash(contract, Interval::point(0.0).sub(fee)?)
    }

    /// The trigger depends on the isolated position, not on the free
    /// wallet. Keep the Mark's native precision through the notional
    /// conversion. A straddled tier is not assigned to either side.
    pub(crate) fn liquidation(&self, contract: &crate::contracts::Contract) -> Result<bool> {
        if self.inventory == 0 { return Ok(false); }
        let Some([low, high]) = self.isolated_basis else {
            return if contract.liquidation_fee_18.is_some() {
                Err("Unknown: position has no reconciled isolated basis".into())
            } else { Ok(false) };
        };
        let mark = self.official_mark_exact_atoms.filter(|&mark| mark > 0)
            .ok_or("Unknown: liquidation requires an Official Mark")?;
        let scale = 10_i128.pow(crate::facts::MARK_EXACT_SCALE.into());
        let units = i128::from(self.inventory).abs().checked_mul(contract.units().lot.into())
            .and_then(|q| q.checked_mul(contract.notional_multiplier().ok()?))
            .ok_or("Unknown: liquidation quantity overflow")?;
        let remainder = (mark % scale).checked_mul(units).ok_or("Unknown: fractional notional overflow")?;
        let floor = (mark / scale).checked_mul(units).and_then(|v| v.checked_add(remainder / scale))
            .ok_or("Unknown: liquidation notional overflow")?;
        let ceil = floor.checked_add(i128::from(remainder % scale != 0)).ok_or("Unknown: liquidation rounding overflow")?;
        let floor = if self.rounded_mark {
            let below = mark.checked_sub(scale / 2).filter(|&v| v > 0)
                .ok_or("Unknown: projected Mark has no positive floor")?;
            (below / scale).checked_mul(units)
                .and_then(|v| v.checked_add((below % scale).checked_mul(units)? / scale))
                .ok_or("Unknown: projected Mark notional overflow")?
        } else { floor };
        let tier = contract.maintenance.iter().find(|tier| tier.floor <= floor && ceil < tier.cap)
            .ok_or("Unknown: Mark interval crosses a maintenance tier")?;
        let lower = crate::risk::maintenance(floor, &contract.maintenance)
            .map_err(|e| format!("Unknown: {e}"))?;
        let upper = crate::risk::maintenance(ceil, &contract.maintenance)
            .map_err(|e| format!("Unknown: {e}"))?;
        let (lo, hi) = if self.inventory > 0 { (floor, ceil) } else { (-ceil, -floor) };
        let equity_lo = low.checked_add(lo).ok_or("Unknown: isolated equity overflow")?;
        let equity_hi = high.checked_add(hi).ok_or("Unknown: isolated equity overflow")?;
        if equity_lo > upper { return Ok(false); }
        let rounded = floor.checked_mul(tier.rate_numerator).ok_or("Unknown: tier overflow")?
            % tier.rate_denominator != 0;
        if equity_hi <= lower - i128::from(rounded) { return Ok(true); }
        Err("Unknown: isolated collateral straddles the liquidation trigger".into())
    }

    pub(crate) fn settled(&self) -> bool {
        self.orders == [None; 2]
            && self.unreported == [None; 2]
            && self.pending == [None; 2]
            && self.deferred == [None; 2]
            && self.awaiting_receipt == [None; 2]
            && self.reduce.is_none()
    }


    /// Drop a held intent that can no longer be sent.
    fn abandon_deferred(&mut self, side: usize) {
        self.deferred[side] = None;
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

    /// The price whose displayed level `own_level` follows on `side`: the
    /// working order's, else the in-flight replacement's (not once its
    /// effect is applied), else the held intent's.
    pub(crate) fn own_level_price(&self, side: usize) -> Option<i64> {
        self.orders[side].map(|order| order.price_ticks)
            .or_else(|| self.pending[side].filter(|_| self.awaiting_receipt[side].is_none())
                .and_then(|command| command.replacement).map(|order| order.price_ticks))
            .or_else(|| self.deferred[side].and_then(|deferred| deferred.command.replacement).map(|order| order.price_ticks))
            .filter(|price| *price > 0)
    }

    /// One change, then the own levels whose price is no longer the side's
    /// own price are dropped: a level is followed only for the price it
    /// was read at.
    fn apply(&mut self, time_support: [u64; 2], change: Change) -> Result<Option<Fill>> {
        let fill = self.apply_inner(time_support, change)?;
        for side in 0..2 {
            if self.own_level[side].is_some_and(|level| Some(level.price_ticks) != self.own_level_price(side)) {
                self.own_level[side] = None;
            }
        }
        Ok(fill)
    }

    /// The changes of the reduction slot: its send, ageing, answer, report
    /// and rejection. None when the change is not the slot's.
    fn apply_reduce(&mut self, change: Change) -> Result<Option<()>> {
        let slot = self.reduce;
        let ours = |side: usize, command: u64| slot.is_some_and(|reduce| reduce.side == side && reduce.command.id == command);
        match change {
            Change::Send { side, command } if command.kind == CommandKind::Reduce => {
                if side > 1 || slot.is_some() || !command.has_valid_intent() {
                    return Err("invalid joint reduction send".into());
                }
                self.reduce = Some(InFlightReduce { side, command, phase: 0, executed: None });
            }
            Change::ReducePhase { phase } => {
                let reduce = self.reduce.as_mut().ok_or("a reduction phase without a reduction in flight")?;
                if reduce.executed.is_some() {
                    return Err("an answered reduction does not age".into());
                }
                reduce.phase = phase;
            }
            Change::Reduction { side, command, filled_lots, cost_ticks } => {
                let reduce = self.reduce.filter(|_| ours(side, command)).ok_or("joint reduction answers no in-flight reduction")?;
                let requested = reduce.command.replacement.ok_or("joint reduction lacks its size")?.lots;
                if reduce.executed.is_some() || filled_lots > requested || cost_ticks.validate().is_err() || cost_ticks.lower < 0.0 {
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
                if filled_lots == 0 {
                    // Nothing executed: the IOC answer is final.
                    self.reduce = None;
                } else {
                    // Executed: the position moved; the reduction stays in
                    // flight, unreported, until its report (Core's
                    // reduce_in_flight / terminal_execution_unreconciled).
                    self.reduce = Some(InFlightReduce { executed: Some(filled_lots), ..reduce });
                }
            }
            Change::Receipt { side, command } if ours(side, command) => {
                if slot.is_some_and(|reduce| reduce.executed.is_none()) {
                    return Err("a reduction report precedes its execution".into());
                }
                self.reduce = None;
            }
            Change::Resolve { side, command, effect } if ours(side, command) => {
                if effect != Effect::Reject || slot.is_some_and(|reduce| reduce.executed.is_some()) {
                    return Err("a reduction resolves only by its rejection".into());
                }
                self.reduce = None;
            }
            _ => return Ok(None),
        }
        Ok(Some(()))
    }

    fn apply_inner(&mut self, time_support: [u64; 2], change: Change) -> Result<Option<Fill>> {
        if self.apply_reduce(change)?.is_some() {
            return Ok(None);
        }
        let side = match change {
            // No transition that moves fills reads the Mark: the forward
            // Mark law's whole-atom bases rest on it (`mark_risk::
            // quantized_basis`); a policy acting on margin would revisit it.
            Change::EconomicBbo(_) | Change::OfficialMark { .. } => return Ok(None),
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
            Change::OwnLevelSet { side, level } => {
                if level.is_some_and(|level| Some(level.price_ticks) != self.own_level_price(side)) {
                    return Err("an own displayed level at a price that is not the own price".into());
                }
                *self.own_level.get_mut(side).ok_or("unknown side of an own displayed level")? = level;
                return Ok(None);
            }
            Change::OwnLevelAdd { side, lots } | Change::OwnLevelRemove { side, lots } => {
                let level = self.own_level.get_mut(side).ok_or("unknown side of an own displayed level")?
                    .as_mut().ok_or("Unknown: the own displayed level is not tracked")?;
                level.lots = if matches!(change, Change::OwnLevelAdd { .. }) {
                    level.lots.checked_add(lots).ok_or("own displayed level overflow")?
                } else {
                    level.lots.checked_sub(lots).ok_or("own displayed level removal exceeds the level")?
                };
                return Ok(None);
            }
            Change::Send { side, .. }
            | Change::Abandon { side, .. }
            | Change::RemoveAhead { side, .. }
            | Change::Serve { side, .. }
            | Change::Receipt { side, .. }
            | Change::Resolve { side, .. }
            | Change::Reduction { side, .. } => side,
            Change::ReducePhase { .. } => unreachable!("handled by the reduction slot"),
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
        match change {
            Change::EconomicBbo(_) | Change::OfficialMark { .. } | Change::LevelSet { .. } | Change::Report { .. }
            | Change::LevelAdd { .. } | Change::LevelRemove { .. } | Change::OwnLevelSet { .. }
            | Change::OwnLevelAdd { .. } | Change::OwnLevelRemove { .. } => unreachable!(),
            Change::Reduction { .. } | Change::ReducePhase { .. } => unreachable!("handled by the reduction slot"),
            Change::Send { mut command, .. } => {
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
                    || deferred.is_some_and(|deferred| deferred.command != command)
                {
                    return Err("invalid joint command send".into());
                }
                if deferred.is_some() {
                    self.deferred[side] = None;
                }
                // Amend quantities include executions the sender has yet
                // to see. Held intents already paid these fills at Serve.
                if let Some(hidden) = &mut self.unreported[side]
                    && hidden.view.key.id == command.key.id
                    && matches!(command.kind, CommandKind::Amend { previous_generation }
                        if previous_generation == hidden.view.key.generation)
                    && let Some(requested) = &mut command.replacement
                {
                    if deferred.is_some() {
                        hidden.netted[0] = std::mem::take(&mut hidden.netted[1]);
                    } else {
                        hidden.netted[0] = requested.lots.min(hidden.lots);
                        requested.lots -= hidden.netted[0];
                    }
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
            Change::Serve { lots, .. } => {
                let Some(working) = order else {
                    return Ok(None);
                };
                // The one FIFO service (§3, `execution::QueueBelief`) on this latent
                // queue: A' = max(A − V, 0), f = min(Q, max(V − A, 0)).
                let (fill, ahead) = served_point(working.ahead, lots, working.remaining)?;
                working.ahead = ahead;
                let key = working.key;
                let price_ticks = working.price_ticks;
                // Service is reported later (`Change::Report`).
                if fill > 0 {
                    // The view stays the order the Trader last saw; fills of
                    // a later generation of the same order add to the lots
                    // its next report carries.
                    let view = *working;
                    let unreported = self.unreported[side].get_or_insert(Unreported { view, lots: 0, netted: [0; 2] });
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
                    let netted = requested.lots.min(fill);
                    requested.lots -= netted;
                    if let Some(unreported) = &mut self.unreported[side] {
                        unreported.netted[0] = unreported.netted[0].saturating_add(netted);
                    }
                }
                if let Some(deferred) = &mut self.deferred[side]
                    && deferred.command.key.id == key.id
                    && matches!(deferred.command.kind, CommandKind::Amend { previous_generation } if previous_generation == key.generation)
                    && let Some(requested) = &mut deferred.command.replacement
                {
                    let netted = requested.lots.min(fill);
                    requested.lots -= netted;
                    if let Some(unreported) = &mut self.unreported[side] {
                        unreported.netted[1] = unreported.netted[1].saturating_add(netted);
                    }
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
                    lots: fill,
                }));
            }
            Change::Resolve {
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
                self.pending[side] = None;
                self.sent_ns[side] = None;
                self.receipt_reports_fills(side, pending, outcome);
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
            }
        }
        Ok(None)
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

    /// Economic reward and net cash of one protective reduce-only sweep
    /// (final design §5.2, the authorized disposal): `lots` filled on
    /// order `side` (0 buys from the asks, 1 sells into the bids) at the external
    /// book's conditional cost enclosure `cost_ticks` from the mid summed over the
    /// filled lots (`DisposalDepthLaw::sweep`), taken as the economic mid X
    /// (own orders are cancelled before the sweep). Average execution price
    /// X ∓ cost/lots ticks; the fee is the official taker fee at that
    /// price, enclosing schedule rounding over every lot partition (fee
    /// linear in price: the expected fee is the fee of the expected
    /// notional). A cost known only within an enclosure (a touch-limit
    /// IOC past an improved best) encloses both the slippage and the fee.
    pub(crate) fn taker_reduction(
        &self, price: Option<EconomicPrice>, side: usize, lots: u64, cost_ticks: Interval,
    ) -> Result<(Interval, Interval)> {
        self.taker_reduction_with_fee(price, side, lots, cost_ticks).map(|(profit, cash, _)| (profit, cash))
    }

    /// `taker_reduction` with the taker fee it charged, at the
    /// reduction's own execution prices (money, nonnegative).
    pub(crate) fn taker_reduction_with_fee(
        &self, price: Option<EconomicPrice>, side: usize, lots: u64, cost_ticks: Interval,
    ) -> Result<(Interval, Interval, Interval)> {
        let taker = self.taker_fee.as_ref()
            .ok_or("Unknown: a protective reduction outside the terminal segment has no taker schedule")?;
        if side > 1 || cost_ticks.validate().is_err() {
            return Err("invalid protective reduction".into());
        }
        if lots == 0 {
            return Ok((Interval::point(0.0), Interval::point(0.0), Interval::point(0.0)));
        }
        let x = price.ok_or("Unknown: protective reduction lacks its economic BBO")?;
        let quantity = self.quantity_atoms(lots)?;
        // Buying from the asks: execution above the mid; selling: below.
        let direction = if side == 0 { 1.0 } else { -1.0 };
        let tick = self.contract.units().tick as f64;
        let averages = [cost_ticks.lower, cost_ticks.upper]
            .map(|cost| x.half_atoms() + direction * cost * tick / lots as f64);
        if averages.iter().any(|average| !(average.is_finite() && *average >= 1.0)) {
            return Err("protective reduction price leaves the representable range".into());
        }
        let (low, high) = (averages[0].min(averages[1]), averages[0].max(averages[1]));
        let fee_at = |atoms: f64| -> Result<Interval> {
            let atoms = i64::try_from(atoms as i128).map_err(|_| "reduction price overflow")?;
            taker.execution(atoms, self.contract.units().lot)
                .and_then(|fee| fee.mul(Interval::from_integer(i128::from(lots))).ok())
                .ok_or_else(|| "protective reduction fee is not representable".into())
        };
        let fee = fee_at(low.floor())?.hull(fee_at(high.ceil())?);
        // Economic reward: s·q·(X − price) − fee = −q·cost·tick − fee.
        // The cost sums the per-lot distances: one lot's atoms times it.
        let lot = self.quantity_atoms(1u64)?;
        let slippage = super::super::reward::tick_offset_value(self.contract, lot, cost_ticks.lower)?
            .hull(super::super::reward::tick_offset_value(self.contract, lot, cost_ticks.upper)?);
        let profit = Interval::point(0.0).sub(slippage)?.sub(fee)?;
        // Net cash: −signed q × price − fee, signed q = +q (buy) or −q (sell).
        let signed = if side == 0 { quantity } else { -quantity };
        let at_mid = x.inventory_value(self.contract, signed)?;
        let offset = slippage;
        let cash = Interval::point(0.0).sub(at_mid)?.sub(offset)?.sub(fee)?;
        Ok((profit, cash, fee))
    }

    pub(crate) fn maker_execution(&self, price: Option<EconomicPrice>, fill: Fill) -> Result<(Interval, Interval)> {
        let quantity = self.quantity_atoms(fill.lots)?;
        let limit = fill.price_ticks.checked_mul(self.contract.units().tick)
            .ok_or("joint Maker limit price overflow")?;
        // Service identifies the order's limit and filled amount, but not
        // the partition of the amount into venue executions.
        let fee = self.maker_fee.split_lot(fill.price_ticks)
            .map(|fee| fee.mul(Interval::from_integer(i128::from(fill.lots))))
            .transpose()?;
        let execution_price = limit;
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
















#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    

    fn start() -> State {
        State {
            market: 0,
            economic_bbo_atoms: None,
            touch_lots: [None; 2],
            own_level: [None; 2],
            official_mark_exact_atoms: None,
            rounded_mark: false,
            isolated_basis: None,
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
            ahead_bound: [None; 2],
            seen_remaining: [None; 2],
            fills: [0; 2],
            inventory: 0,
            reduce: None,
        }
    }


    pub(crate) fn test_contract() -> Contract {
        use crate::contracts::{AccountPolicy, Capabilities, FeeSchedule, MarginMode, PositionMode};
        use crate::joint::controller::Identity;
        use crate::rules::{LimitRules, Units};

        Contract {
            identity: Identity {
                venue: "venue".into(), account: "account".into(), instrument: "pair".into(),
                settlement_currency: "USDC".into(),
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
            liquidation_fee_18: None,
            price_band: None,
            fee_schedule: Some(FeeSchedule {
                venue: "venue".into(), instrument: "pair".into(), account: "account".into(),
                source: "test".into(), version: 1, effective_ms: 1, expires_ms: None,
                maker_fee_millibp: 10_000, taker_fee_millibp: 10_000,
                fee_currency: "USDC".into(), eligible: true, rounding_scale: 2,
            }),
        }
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
        // The effect applied at the cut, its receipt pending.
        state.orders[0] = Some(replacement);
        state.awaiting_receipt[0] = Some(AwaitingReceipt { outcome: CommandOutcome::Installed, outcome_support_ns: [state.time; 2] });
        state.apply([state.time; 2], Change::RemoveAhead { side: 0, price_ticks: 100, lots: 1 }).unwrap();
        let fill = state.apply([state.time; 2], Change::Serve { side: 0, price_ticks: 100, lots: 2 }).unwrap();
        assert!(fill.is_none());
        assert_eq!(state.orders[0], Some(replacement));
        let fill = state.apply([state.time; 2], Change::Serve { side: 0, price_ticks: 101, lots: 2 })
            .unwrap().unwrap();
        assert_eq!((fill.key, fill.price_ticks, fill.lots), (replacement.key, 101, 1));
        assert!(state.awaiting_receipt[0].is_some());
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
        let (profit, cash) = pricing.taker_reduction(x, 1, 2, Interval::point(3.0)).unwrap();
        assert!((profit.upper + 3.18).abs() < 1e-9 && (profit.lower + 3.20).abs() < 1e-9, "{profit:?}");
        assert!((cash.upper - 198.82).abs() < 1e-9 && (cash.lower - 198.80).abs() < 1e-9, "{cash:?}");
        // Buying back 1 lot of a short at 0.5 tick above X: 101.5, fee
        // 0.101 or 0.102 rounded to [0.10, 0.11].
        let (profit, cash) = pricing.taker_reduction(x, 0, 1, Interval::point(0.5)).unwrap();
        assert!((profit.upper + 0.60).abs() < 1e-9 && (profit.lower + 0.61).abs() < 1e-9, "{profit:?}");
        assert!((cash.upper + 101.60).abs() < 1e-9 && (cash.lower + 101.61).abs() < 1e-9, "{cash:?}");
        // Nothing swept: no reward. Ordinary segments have no taker schedule.
        assert_eq!(pricing.taker_reduction(x, 1, 0, Interval::point(0.0)).unwrap().0, Interval::point(0.0));
        let ordinary = EventPricing { taker_fee: None, ..pricing };
        assert!(ordinary.taker_reduction(x, 1, 1, Interval::point(0.0)).unwrap_err().to_string().starts_with("Unknown"));

        let reduce = |lots| PendingCommand {
            id: 9, kind: CommandKind::Reduce, key: OrderKey { id: 9, generation: 0 },
            replacement: Some(RequestedOrder { price_ticks: 0, lots }),
        };
        let mut state = State { inventory: 3, orders: [None; 2], ..start() };
        state.apply([state.time; 2], Change::Send { side: 1, command: reduce(2) }).unwrap();
        // More than requested, or past flat, is refused.
        assert!(state.clone().apply([state.time; 2], Change::Reduction { side: 1, command: 9, filled_lots: 3, cost_ticks: Interval::point(0.0) }).is_err());
        state.apply([state.time; 2], Change::Reduction { side: 1, command: 9, filled_lots: 1, cost_ticks: Interval::point(0.5) }).unwrap();
        assert_eq!((state.inventory, state.pending[1]), (2, None));
        // An executed reduction stays in flight, unreported, until its
        // report: no second reduction is sent before it.
        assert!(state.reduce.is_some_and(|reduce| reduce.executed == Some(1)));
        assert!(state.clone().apply([state.time; 2], Change::Send { side: 0, command: reduce(1) }).is_err());
        state.apply([state.time; 2], Change::Receipt { side: 1, command: 9 }).unwrap();
        assert!(state.reduce.is_none());
        // A buy reduction of a long position would increase it.
        state.apply([state.time; 2], Change::Send { side: 0, command: reduce(1) }).unwrap();
        assert!(state.apply([state.time; 2], Change::Reduction { side: 0, command: 9, filled_lots: 1, cost_ticks: Interval::point(0.0) }).is_err());
    }

    /// The kernel's latent-state FIFO is the shared belief primitive on a
    /// point: service A' = max(A − V, 0), f = min(Q, max(V − A, 0)); one
    /// removed lot comes from ahead with ωa/(ωa + B).
    #[test]
    fn latent_queue_transitions_are_the_shared_fifo_primitive() {
        assert_eq!(served_point(2, 5, 2).unwrap(), (2, 0));
        assert_eq!(served_point(4, 1, 3).unwrap(), (0, 3));
        assert_eq!(served_point(1, 3, 5).unwrap(), (2, 0));
        let (ahead, behind) = lot_removal_split(3, 5, 2.0).unwrap();
        assert!((ahead - 6.0 / 11.0).abs() < 1e-15 && (behind - 5.0 / 11.0).abs() < 1e-15);
        assert_eq!(lot_removal_split(0, 4, 1.0).unwrap(), (0.0, 1.0));
        let (all, none) = lot_removal_split(2, 0, 0.5).unwrap();
        assert!((all - 1.0).abs() < 1e-15 && none == 0.0);
    }

    /// The isolated liquidation trigger (#410): isolated equity, the basis
    /// plus the signed notional at the exact Official Mark, against the
    /// maintenance of that notional. Long 2 lots at Mark 100: notional
    /// N = 20000 money atoms, maintenance M = N/10 = 2000. Liquidated at
    /// equity <= M, not above; a basis interval across M is Unknown.
    #[test]
    fn isolated_liquidation_trigger_reads_isolated_equity_against_maintenance() {
        let mut contract = test_contract();
        contract.maintenance = vec![crate::risk::Bracket {
            floor: 0, cap: i128::MAX, rate_numerator: 1, rate_denominator: 10, cumulative: 0,
        }];
        let scale = 10_i128.pow(crate::facts::MARK_EXACT_SCALE.into());
        let notional = contract.notional(100, 2).unwrap();
        let maintenance = crate::risk::maintenance(notional, &contract.maintenance).unwrap();
        assert_eq!((notional, maintenance), (20_000, 2_000));
        let state = |inventory: i64, basis: [i128; 2]| State {
            inventory, orders: [None; 2], isolated_basis: Some(basis),
            official_mark_exact_atoms: Some(100 * scale), ..start()
        };
        let long = |basis: i128| state(2, [basis; 2]);
        assert!(!long(-notional + notional / 2).liquidation(&contract).unwrap());
        assert!(long(-notional).liquidation(&contract).unwrap());
        assert!(long(-notional + maintenance).liquidation(&contract).unwrap());
        assert!(!long(-notional + maintenance + 1).liquidation(&contract).unwrap());
        // A short's equity is its basis less the notional.
        assert!(!state(-2, [notional + notional / 2; 2]).liquidation(&contract).unwrap());
        assert!(state(-2, [notional + maintenance; 2]).liquidation(&contract).unwrap());
        let straddle = state(2, [-notional, -notional + notional / 2]).liquidation(&contract);
        assert!(straddle.unwrap_err().to_string().starts_with("Unknown"));
        // Flat never liquidates; a position without a reconciled basis
        // under a liquidation fee schedule is Unknown, never safe.
        assert!(!state(0, [0; 2]).liquidation(&contract).unwrap());
        contract.liquidation_fee_18 = Some(1);
        let unbased = State { isolated_basis: None, ..long(0) };
        assert!(unbased.liquidation(&contract).unwrap_err().to_string().starts_with("Unknown"));
    }

    /// A partial isolated reduction debits the isolated basis by the taker
    /// fee it charged at its own execution prices, the fee already in its
    /// net cash, once: selling 2 of 3 lots at 3 ticks of summed cost from
    /// X = 101 pays [0.18, 0.20] (see the reduction test above). The kept
    /// lot retains a third of the zero basis, and the fee moves the basis
    /// by [-20, 0] cents (debits round down, credits up).
    #[test]
    fn partial_isolated_reduction_debits_its_own_taker_fee_once() {
        let contract = test_contract();
        let pricing = EventPricing {
            contract: &contract,
            maker_fee: MakerFee::new(&contract, 1_000_000).unwrap(),
            taker_fee: Some(MakerFee::taker(&contract, 1_000_000).unwrap()),
        };
        let x = Some(EconomicPrice::from_bbo_atoms(100, 102).unwrap());
        let (profit, cash, fee) = pricing.taker_reduction_with_fee(x, 1, 2, Interval::point(3.0)).unwrap();
        assert!((fee.lower - 0.18).abs() < 1e-9 && (fee.upper - 0.20).abs() < 1e-9, "{fee:?}");
        assert_eq!((profit, cash), pricing.taker_reduction(x, 1, 2, Interval::point(3.0)).unwrap());
        let mut state = State { inventory: 1, orders: [None; 2], isolated_basis: Some([0; 2]), ..start() };
        state.collateral_fill(&contract, 3, 0, fee).unwrap();
        assert_eq!(state.isolated_basis, Some([-20, 0]));
        // Closing to flat releases the whole basis: no fee is carried.
        let mut flat = State { inventory: 0, orders: [None; 2], isolated_basis: Some([-5, 5]), ..start() };
        flat.collateral_fill(&contract, 3, 0, fee).unwrap();
        assert_eq!(flat.isolated_basis, Some([0; 2]));
    }
}
