//! The terminal and calendar pieces of the one value release (final design
//! §5.2; #407 A2, #410 A5): the authorized disposal after T and its value
//! G_X at T, the switch at T, and Regular Funding calendar jumps. All of
//! them use the same rows (`generator::build_rows`), projection and value
//! propagation (`value::evaluate`, `value::calendar_jump`) as the ordinary
//! segment: there is no second solver.
//!
//! Disposal (§5.2). At T ordinary new Post/Amend operation stops: every
//! held intent is abandoned and the authorized disposal policy reacts on
//! the observed state: it cancels each working order and, once no order
//! works or is in flight on either side, reduces the position by Core's
//! own rule (`terminal::disposal_action`: a reduce-only IOC at the
//! opposite touch, a reduce-only market order, or nothing where Core
//! refuses) (`DisposalPolicy`). In-flight and late
//! commands and their executions keep their real lifecycle; nothing is
//! cleared without its event.
//!
//! At T_g, a terminal row needs a net-wealth closeout certificate from
//! `terminal::covered_closeout`. A settled wealth state has zero remaining
//! growth. Uncertified obligations keep their value unavailable.

use super::interval::Interval;
use super::inventory::{SolverWork, reserve_solver_items};
use super::kernel::generator::{
    ModelState, Observable, ReactivePolicy, Representatives, WealthRead,
};
use super::kernel::joint_fill::{Change, CommandKind, PendingCommand, RequestedOrder};
use crate::Result;
use crate::joint::control::OrderKey;

/// Model command identities of the disposal's commands. They live only in
/// model states (never sent: the Trader's real commands carry Core
/// identities), are fixed so equal observations give equal states, and lie
/// above every Core identity.
pub(crate) const DISPOSAL_CANCEL_IDS: [u64; 2] = [u64::MAX - 1, u64::MAX - 2];
pub(crate) const DISPOSAL_REDUCE_ID: u64 = u64::MAX - 3;

/// The authorized disposal policy of §5.2 on the observed state: the
/// action Core itself takes there.
///
/// - No ordinary intent survives T: every waiting intent is abandoned.
/// - Each order the Trader sees working, with no command in flight on it,
///   is cancelled.
/// - Once no order is seen and no command is in flight on either side, the
///   position is reduced by Core's one rule (`terminal::disposal_action`,
///   the same `reduce_for_available` Core sends from): a reduce-only IOC
///   limit at the opposite touch of the observed BBO (`TouchLimit`), a
///   reduce-only market order (`Market`, price 0), or nothing where Core
///   refuses (`Refused`) or is flat (`Settled`).
///
/// Core reduces again only after the previous reduction's execution is
/// settled (`State::exit_reduce`: no Reduce in flight, no unsettled
/// terminal report). The policy waits while a command is in flight on
/// either side; that the reduction stays in flight until its fill reports
/// are booked is the kernel's transition of the reduction (see the PR:
/// required A1 change), not a reaction here.
pub(crate) struct DisposalPolicy<'a> {
    pub contract: &'a crate::contracts::Contract,
}

impl DisposalPolicy<'_> {
    /// The same-side quantities that can still execute, in lots, as the
    /// Trader knows them (the Core ledger's): (side, lots) with +1 buys,
    /// −1 sells. A shown order counts its remainder; an order under a Cancel
    /// in flight its known remainder (`Observable::own_remaining`: what the
    /// Trader last saw less the fills reported since); a Post in flight its
    /// requested lots; an Amend in flight the larger of the old order's
    /// known remainder and the replacement's lots (Core's obligation of a
    /// reachable old and new generation). None when a remainder is not
    /// known (the policy then sizes no reduction).
    fn obligations(observed: &Observable) -> Option<Vec<(i64, i64)>> {
        let mut obligations = Vec::new();
        for side in 0..2 {
            let sign = if side == 0 { 1 } else { -1 };
            let lots = match (observed.in_flight[side], observed.orders[side]) {
                (Some(command), _) => match command.kind {
                    CommandKind::Cancel => observed.own_remaining[side]?,
                    CommandKind::Amend { .. } => observed.own_remaining[side]?
                        .max(command.replacement.map_or(0, |order| order.lots)),
                    _ => command.replacement.map_or(0, |order| order.lots),
                },
                (None, Some(order)) => order.remaining,
                (None, None) => continue,
            };
            obligations.push((sign, i64::try_from(lots).ok()?));
        }
        Some(obligations)
    }
}

impl ReactivePolicy for DisposalPolicy<'_> {
    fn wealth_is_final(&self, state: &super::kernel::joint_fill::State) -> bool {
        super::terminal::wealth_is_final(state)
    }


    fn continuation_state(&self, state: ModelState) -> ModelState {
        super::terminal::disposal_continuation(state)
    }

    fn react(&self, observed: &Observable) -> Result<Vec<Change>> {
        let mut changes = Vec::new();
        // No ordinary intent survives T.
        for side in 0..2 {
            if let Some(waiting) = observed.waiting[side] {
                changes.push(Change::Abandon { side, command: waiting.command.id });
            }
        }
        for side in 0..2 {
            if observed.in_flight[side].is_some() {
                continue;
            }
            if let Some(order) = observed.orders[side] {
                changes.push(Change::Send {
                    side,
                    command: PendingCommand {
                        id: DISPOSAL_CANCEL_IDS[side], kind: CommandKind::Cancel, key: order.key, replacement: None,
                    },
                });
            }
        }
        // The reduction, in Core's order (`protective_exit_plan`): a round
        // that cancels sends no reduction (`cancelling_own_orders_first`);
        // the next one, with the cancels in flight, sends it, one at a
        // time, sized by Core's own rule (`engine::disposal_available`: the
        // position less every same-side quantity that can still execute;
        // an opposite-side obligation refuses until its receipt) and priced
        // by `terminal::disposal_action`.
        let cancelling = changes.iter().any(|change| matches!(change, Change::Send { command, .. } if command.kind == CommandKind::Cancel));
        if !cancelling && !observed.reducing && let Some(obligations) = Self::obligations(observed) {
            if let Ok(available) = crate::engine::disposal_available(observed.inventory, obligations) {
                let reduce = |side: usize, price_ticks: i64, lots: u64| Change::Send {
                    side,
                    command: PendingCommand {
                        id: DISPOSAL_REDUCE_ID,
                        kind: CommandKind::Reduce,
                        key: OrderKey { id: DISPOSAL_REDUCE_ID, generation: 0 },
                        replacement: Some(RequestedOrder { price_ticks, lots }),
                    },
                };
                let signed = observed.inventory.signum() * available;
                match super::terminal::disposal_action(self.contract, signed, observed.economic_bbo_atoms)? {
                    super::terminal::DisposalAction::TouchLimit { side, lots, price_ticks } => {
                        changes.push(reduce(side, price_ticks, lots));
                    }
                    super::terminal::DisposalAction::Market { side, lots } => changes.push(reduce(side, 0, lots)),
                    super::terminal::DisposalAction::Refused(_) | super::terminal::DisposalAction::Settled => {}
                }
            }
        }
        Ok(changes)
    }
}

/// The venue's legal sizes of a reference command at a model state
/// (§6.1 legal domain): at least the venue's least order at the price
/// (tick, lot, minimum quantity and notional, `Contract::minimum_post_lots`)
/// and at most its largest order (`LimitRules::max_quantity`), in lots.
/// An Amend's total includes what the order already filled, which a model
/// state does not carry: the same least size is required of the
/// replacement's remainder, a restriction of the legal domain, never an
/// illegal size. The mandate's Post capacity and the inventory room are
/// the domain's own bounds (`reference::Domain::maximum_inventory_lots`).
pub(crate) struct VenueSizes<'a> {
    pub contract: &'a crate::contracts::Contract,
    pub tick_atoms: i64,
}

impl super::reference::SizeRule for VenueSizes<'_> {
    fn sizes(&self, _side: usize, price_ticks: i64, _amend: bool) -> Result<(u64, u64)> {
        let price_atoms = price_ticks.checked_mul(self.tick_atoms).ok_or("reference command price overflow")?;
        let least = u64::try_from(self.contract.minimum_post_lots(price_atoms)?)
            .map_err(|_| "negative venue minimum lots")?.max(1);
        let lot = self.contract.units().lot;
        let most = u64::try_from(self.contract.limits.max_quantity / lot).map_err(|_| "negative venue maximum lots")?;
        Ok((least, most))
    }
}

/// The switch at T: every ordinary row's canonical state takes the
/// disposal reaction and is read on the disposal rows of the continuation
/// state it reaches (interpolated in wealth when the disposal
/// representation interpolates). A wealth state that has not crossed every
/// ordinary Funding boundary (`funding_cursor`) cannot enter the disposal
/// strip: its row has no successor (it is unavailable at the jump).
/// `add_points` first registers the switched states as the disposal rows'
/// exposure; `reads` reads their rows once the disposal rows are built.
pub(crate) struct Switch {
    /// Per ordinary row: the disposal state its reaction reaches, whether
    /// it is wealth-final (read as its own row), and its actual wealth.
    points: Vec<Option<SwitchPoint>>,
    /// Per ordinary row: the switch's immediate log-wealth increment.
    pub reward: Vec<Interval>,
}

#[derive(Clone, Copy)]
struct SwitchPoint {
    state: ModelState,
    wealth_final: bool,
    wealth: Interval,
}

/// One ordinary row's read of the disposal values at the switch, and the
/// actual wealth a wealth-final continuation is entered at.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SwitchRead {
    pub read: WealthRead,
    pub entry: Option<Interval>,
}

impl Switch {
    pub(crate) fn new(
        ordinary: &Representatives, policy: &dyn ReactivePolicy,
        funding_cursor: usize, work: &mut dyn SolverWork,
    ) -> Result<Self> {
        reserve_solver_items::<(Option<SwitchPoint>, Interval)>(work, ordinary.len())?;
        let mut points = Vec::with_capacity(ordinary.len());
        let mut reward = Vec::with_capacity(ordinary.len());
        for node in &ordinary.nodes {
            work.charge(1)?;
            let state = node.state;
            let Some(wealth) = state.wealth.map(|wealth| wealth.interval()) else {
                points.push(None);
                reward.push(Interval::point(0.0));
                continue;
            };
            if state.funding_cursor != funding_cursor {
                points.push(None);
                reward.push(Interval::point(0.0));
                continue;
            }
            let mut next = state;
            for change in policy.react(&Observable::of(&state))? {
                next.core.apply_change([0; 2], change)?;
            }
            let next = next.without_transient();
            let wealth_final = policy.wealth_is_final(&next.core);
            points.push(Some(SwitchPoint { state: policy.continuation_state(next), wealth_final, wealth }));
            reward.push(Interval::point(0.0));
        }
        Ok(Self { points, reward })
    }

    /// Register the switched states as conditional exposure of the
    /// disposal rows: a wealth-final continuation as its own row, any other
    /// on the rows its wealth is read on.
    pub(crate) fn add_points(&self, disposal: &mut Representatives, work: &mut dyn SolverWork) -> Result<()> {
        for point in self.points.iter().flatten() {
            disposal.add_exposure_at(point.state, 1.0, point.wealth_final, work)?;
        }
        Ok(())
    }

    /// Per ordinary row: its read of the disposal rows. Rows outside the
    /// disposal strip have none.
    pub(crate) fn reads(&self, disposal: &Representatives) -> Result<Vec<Option<SwitchRead>>> {
        self.points.iter().map(|point| match point {
            None => Ok(None),
            Some(point) => match disposal.lookup(&point.state, point.wealth_final) {
                Some(read) => Ok(Some(SwitchRead { read, entry: point.wealth_final.then_some(point.wealth) })),
                None => Err("switched point has no disposal row".into()),
            },
        }).collect()
    }

    /// Per ordinary row: its successor law over disposal rows.
    pub(crate) fn successors(&self, disposal: &Representatives) -> Result<Vec<Vec<(usize, f64)>>> {
        Ok(Self::laws(&self.reads(disposal)?))
    }

    pub(crate) fn laws(reads: &[Option<SwitchRead>]) -> Vec<Vec<(usize, f64)>> {
        reads.iter().map(|read| read.map_or_else(Vec::new, |read| read.read.targets().collect())).collect()
    }
}

/// Regular Funding cash −u·q·M·f at a canonical state.
/// A model state's Mark may be the
/// forward law's half-atom ceiling of the true one
/// (`mark_risk::quantized_basis`): the cash encloses M over the half atom
/// below it, the reward enclosure carrying that error.
pub(crate) fn funding_cash(
    state: &ModelState, contract: &crate::contracts::Contract, rate: Interval,
) -> Result<Interval> {
    if state.core.inventory == 0 || (rate.lower == 0.0 && rate.upper == 0.0) {
        return Ok(Interval::point(0.0));
    }
    let mark = state.core.official_mark_exact_atoms.ok_or("Unknown: Funding needs an Official Mark")?;
    let atoms = state.core.inventory.checked_mul(contract.units().lot).ok_or("Funding position overflow")?;
    let half_atom = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)) / 2;
    let below = mark.checked_sub(half_atom).filter(|below| *below > 0).ok_or("Funding Mark below one half atom")?;
    let money = |value| super::reward::AccountingMark::from_exact_atoms(value)?.funding_cash(contract, atoms, rate);
    Ok(money(mark)?.hull(money(below)?))
}

pub(crate) fn funded_calendar_successor(
    state: ModelState, ordinal: usize, cash: Interval,
) -> Result<ModelState> {
    if state.wealth.is_none() || state.funding_cursor != ordinal {
        return Err("Unknown: wealth state is outside this Funding boundary".into());
    }
    let mut successor = state;
    successor.advance_wealth(cash)?;
    successor.funding_cursor = ordinal.checked_add(1).ok_or("Funding cursor overflow")?;
    Ok(successor)
}

/// The Funding jump over canonical rows: each row's state receives its
/// Funding cash; a wealth state moves to the rows its funded successor is
/// read on (wealth advanced, cursor past `ordinal`; interpolated when the
/// representation interpolates). A row without wealth or holding inventory
/// without a Mark, outside this boundary, or whose funded successor is no
/// row is unavailable (an infinite reward, no successor). The reads are
/// returned for their interpolation error.
#[cfg(test)]
pub(crate) fn funding_jump(
    states: &[ModelState], contract: &crate::contracts::Contract, rate: Interval,
    ordinal: usize,
) -> Result<(Vec<Interval>, Vec<Vec<(usize, f64)>>)> {
    let exact: std::collections::BTreeMap<_, _> = states.iter().enumerate()
        .filter(|(_, state)| state.wealth.is_some())
        .map(|(row, state)| (state.canonical(), row)).collect();
    let jump = funding_jump_rows(states.iter().copied(), contract, rate, ordinal, |successor| {
        exact.get(&successor.canonical()).map(|&row| WealthRead {
            left: row, right: row, weight: 0.0, wealth: successor.wealth.map_or(Interval::point(0.0), |wealth| wealth.interval()),
            exact: true,
        })
    })?;
    Ok((jump.reward, jump.successors))
}

/// One Funding jump over a representation's rows.
pub(crate) struct FundingJump {
    pub reward: Vec<Interval>,
    pub successors: Vec<Vec<(usize, f64)>>,
    pub reads: Vec<Option<WealthRead>>,
}

pub(crate) fn funding_jump_for_representatives(
    representatives: &Representatives, contract: &crate::contracts::Contract, rate: Interval,
    ordinal: usize,
) -> Result<FundingJump> {
    funding_jump_rows(representatives.nodes.iter().map(|node| node.state), contract, rate, ordinal, |successor| {
        representatives.lookup(successor, false)
    })
}

fn funding_jump_rows(
    states: impl ExactSizeIterator<Item = ModelState>, contract: &crate::contracts::Contract,
    rate: Interval, ordinal: usize, target_read: impl Fn(&ModelState) -> Option<WealthRead>,
) -> Result<FundingJump> {
    let mut reward = Vec::with_capacity(states.len());
    let mut successors = Vec::with_capacity(states.len());
    let mut reads = Vec::with_capacity(states.len());
    for state in states {
        let jumped = (|| -> Result<Option<(Interval, WealthRead)>> {
            let cash = match funding_cash(&state, contract, rate) {
                Ok(cash) => cash,
                Err(reason) if reason.starts_with("Unknown") => return Ok(None),
                Err(reason) => return Err(reason),
            };
            let Some(wealth) = state.wealth else { return Ok(None) };
            let successor = match funded_calendar_successor(state, ordinal, cash) {
                Ok(successor) => successor,
                Err(reason) if reason.starts_with("Unknown") => return Ok(None),
                Err(reason) => return Err(reason),
            };
            let Some(read) = target_read(&successor) else { return Ok(None) };
            Ok(Some((super::reward::log_wealth_transition(wealth.interval(), cash)?.1, read)))
        })()?;
        match jumped {
            Some((value, read)) => {
                reward.push(value);
                successors.push(read.targets().collect());
                reads.push(Some(read));
            }
            None => {
                reward.push(Interval { lower: f64::NEG_INFINITY, upper: f64::INFINITY });
                successors.push(Vec::new());
                reads.push(None);
            }
        }
    }
    Ok(FundingJump { reward, successors, reads })
}

#[cfg(test)]
mod tests {
    use super::*;







    /// The disposal cancels each seen order first, then reduces exactly as
    /// Core's one rule (`terminal::disposal_action`) does at the observed
    /// state: the side, size and limit it gives, price 0 for a market
    /// order, nothing where Core refuses or is flat.
    #[test]
    fn disposal_policy_cancels_then_reduces_by_cores_rule() {
        use crate::control::kernel::joint_fill::Order;
        use crate::control::terminal::{DisposalAction, disposal_action};
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let policy = DisposalPolicy { contract: &contract };
        let order = Order { key: OrderKey { id: 4, generation: 2 }, price_ticks: 100, ahead: 0, remaining: 1 };
        let observed = |inventory, orders| Observable {
            condition: 0, inventory, economic_bbo_atoms: Some([100, 101]), touch_lots: [None; 2], own_level: [None; 2], official_mark_exact_atoms: None,
            orders, in_flight: [None; 2], waiting: [None; 2], ahead_bound: [None; 2], reducing: false, own_remaining: [None; 2],
        };
        let changes = policy.react(&observed(2, [Some(order), None])).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Send { side: 0, command }]
            if command.kind == CommandKind::Cancel && command.key == order.key));
        for inventory in [-3, 2, 0] {
            let changes = policy.react(&observed(inventory, [None, None])).unwrap();
            match disposal_action(&contract, inventory, Some([100, 101])).unwrap() {
                DisposalAction::TouchLimit { side, lots, price_ticks } => assert!(matches!(changes.as_slice(),
                    [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                        && command.replacement == Some(RequestedOrder { price_ticks, lots }))),
                DisposalAction::Market { side, lots } => assert!(matches!(changes.as_slice(),
                    [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                        && command.replacement == Some(RequestedOrder { price_ticks: 0, lots }))),
                DisposalAction::Refused(_) | DisposalAction::Settled => assert!(changes.is_empty()),
            }
        }
    }

    /// Core's order and quantity on a long of 5 with both sides quoted
    /// (`protective_exit_plan` / `exit_reduce`): the round that cancels
    /// sends no reduction; with the ask's Cancel in flight (2 lots known
    /// left) and the bid's already answered, the reduction is |5| − 2 = 3,
    /// the quantity `engine::disposal_available` gives Core; while the
    /// bid's Cancel is still in flight (an obligation on the side the
    /// reduction trades into) none is sent.
    #[test]
    fn disposal_reduces_as_core_after_its_cancels() {
        use crate::control::kernel::joint_fill::Order;
        use crate::control::terminal::{DisposalAction, disposal_action};
        let contract = crate::control::kernel::joint_fill::tests::test_contract();
        let policy = DisposalPolicy { contract: &contract };
        let bid = Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 1 };
        let ask = Order { key: OrderKey { id: 2, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 2 };
        let cancel = |order: Order| PendingCommand { id: 7 + order.key.id, kind: CommandKind::Cancel, key: order.key, replacement: None };
        let observed = |orders: [Option<Order>; 2], in_flight: [Option<PendingCommand>; 2], own_remaining| Observable {
            condition: 0, inventory: 5, economic_bbo_atoms: Some([100, 101]), touch_lots: [None; 2], own_level: [None; 2],
            official_mark_exact_atoms: None, orders, in_flight, waiting: [None; 2], ahead_bound: [None; 2],
            reducing: false, own_remaining,
        };
        // Both orders shown: cancels only.
        let changes = policy.react(&observed([Some(bid), Some(ask)], [None; 2], [Some(1), Some(2)])).unwrap();
        assert!(changes.iter().all(|change| matches!(change, Change::Send { command, .. } if command.kind == CommandKind::Cancel)));
        assert_eq!(changes.len(), 2);
        // Both cancels in flight: the bid's is an obligation on the side the
        // reduction buys back into, so none.
        let both = policy.react(&observed([None; 2], [Some(cancel(bid)), Some(cancel(ask))], [Some(1), Some(2)])).unwrap();
        assert!(both.is_empty(), "{both:?}");
        // The bid's answered: |5| − 2 left on the ask = 3, as Core.
        let changes = policy.react(&observed([None; 2], [None, Some(cancel(ask))], [None, Some(2)])).unwrap();
        let core = crate::engine::disposal_available(5, [(-1, 2)]).unwrap();
        assert_eq!(core, 3);
        match disposal_action(&contract, core, Some([100, 101])).unwrap() {
            DisposalAction::TouchLimit { side, lots, price_ticks } => assert!(matches!(changes.as_slice(),
                [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                    && command.replacement == Some(RequestedOrder { price_ticks, lots }))),
            DisposalAction::Market { side, lots } => assert!(matches!(changes.as_slice(),
                [Change::Send { side: s, command }] if *s == side && command.kind == CommandKind::Reduce
                    && command.replacement == Some(RequestedOrder { price_ticks: 0, lots }))),
            DisposalAction::Refused(_) | DisposalAction::Settled => assert!(changes.is_empty()),
        }
    }
}
