//! Protective reduction at a confirmed position (final design §5.2): the
//! authorized disposal's Reduce, shared by Core and the disposal policy of
//! the value release. The terminal value G itself is solved on the one joint
//! generator by the release (`release.rs`); no separate terminal path
//! evaluator exists.
use super::{
    interval::Interval,
    kernel::{generator::ModelState, joint_fill::{CommandKind, State}},
};

use crate::{contracts::Contract, joint::control::Action};
use serde::Serialize;

/// The venue position is flat and no unresolved command can create
/// inventory. Receipts and reports remain operational obligations, but
/// their already executed economics are in the state's wealth.
pub(super) fn wealth_is_final(state: &State) -> bool {
    state.inventory == 0 && !has_opening_obligation(state)
}

pub(super) fn settled_wealth_is_final(state: &State) -> bool {
    wealth_is_final(state) && state.unreported.iter().all(Option::is_none)
}

fn has_opening_obligation(state: &State) -> bool {
    state.orders.iter().any(Option::is_some)
        || state.deferred.iter().any(|waiting| {
            waiting.is_some_and(|waiting| waiting.command.kind != CommandKind::Cancel)
        })
        || state.pending.iter().zip(&state.awaiting_receipt).any(|(pending, receipt)| {
            receipt.is_none() && pending.is_some_and(|command| command.kind != CommandKind::Cancel)
        })
}

/// One zero-continuation row per calendar phase. At entry the event
/// reward has already used the path's actual wealth. The unit coordinate
/// here represents every positive wealth with an identical zero continuation.
pub(super) fn disposal_continuation(state: ModelState) -> ModelState {
    if !wealth_is_final(&state.core) {
        return state;
    }
    let core = State {
        market: 0,
        economic_bbo_atoms: None,
        touch_lots: [None; 2],
        own_level: [None; 2],
        official_mark_exact_atoms: None,
        rounded_mark: false,
        isolated_basis: None,
        time: 0,
        orders: [None; 2],
        pending: [None; 2],
        deferred: [None; 2],
        awaiting_receipt: [None; 2],
        sent_ns: [None; 2],
        unreported: [None; 2],
        ahead_bound: [None; 2],
        seen_remaining: [None; 2],
        reduce: None,
        fills: [0; 2],
        inventory: 0,
    };
    ModelState {
        print_exit: false,
        core,
        phase: [0; 2],
        funding_cursor: state.funding_cursor,
    }
}

/// Net economic change from valuing the covered residual disposal at cutoff.
/// Both wealth-coordinate and physical-state valuations use this pricing.
pub(super) fn covered_closeout_cash(
    state: &ModelState, contract: &Contract, economics: &super::kernel::generator::RowEconomics<'_>,
    cutoff_ns: u64, sweep: Option<&super::model::DisposalDepthLaw>,
    work: &mut dyn super::inventory::SolverWork,
) -> crate::Result<Option<Interval>> {
    let core = &state.core;
    if wealth_is_final(core) {
        return Ok(Some(Interval::point(0.0)));
    }
    if core.inventory == 0 || has_opening_obligation(core)
        || !contract.fee_schedule.as_ref().is_some_and(|fees| fees.usable_at(cutoff_ns / 1_000_000))
    {
        return Ok(None);
    }

    let Some([bid, ask]) = core.economic_bbo_atoms else { return Ok(None) };
    let tick = economics.tick_atoms;
    if tick <= 0 || bid <= 0 || ask <= bid || bid % tick != 0 || ask % tick != 0 {
        return Ok(None);
    }
    let side = usize::from(core.inventory > 0);
    let lots = core.inventory.unsigned_abs();
    let opposite = 1 - side;
    let touch = [bid, ask][opposite];
    let limit = if let Some(reduce) = core.reduce {
        let Some(request) = reduce.command.replacement else { return Ok(None) };
        if reduce.side != side || reduce.executed.is_some() || request.lots < lots || request.price_ticks < 0 {
            return Ok(None);
        }
        (request.price_ticks != 0).then_some(request.price_ticks)
    } else {
        // A new reduction must still be eligible under the observable
        // disposal policy. Administrative obligations can coexist with a
        // reduction already in flight, but may still block a new send.
        if core.pending.iter().any(Option::is_some) || core.deferred.iter().any(Option::is_some)
            || core.unreported.iter().any(Option::is_some)
        {
            return Ok(None);
        }
        match disposal_action(contract, core.inventory, core.economic_bbo_atoms)? {
            DisposalAction::TouchLimit { lots: covered, price_ticks, .. } if covered == lots => Some(price_ticks),
            DisposalAction::Market { lots: covered, .. } if covered == lots => None,
            _ => return Ok(None),
        }
    };

    let x = super::reward::EconomicPrice::from_bbo_atoms(bid, ask)?;
    let cost_ticks = if let Some(limit) = limit {
        // BookTicker depth is rounded up to lots; one less than the
        // rounded quantity is covered even when the depth was fractional.
        if core.touch_lots[opposite].is_none_or(|depth| depth.saturating_sub(1) < lots)
            || (side == 0 && limit < touch / tick) || (side == 1 && limit > touch / tick)
        {
            return Ok(None);
        }
        Interval::from_integer(i128::from(ask - bid))
            .mul(Interval::from_integer(i128::from(lots)))?
            .div_positive(Interval::from_integer(2 * i128::from(tick)))?
    } else {
        let Some(law) = sweep.filter(|law| law.tick_atoms == tick && law.lot_atoms == contract.units().lot)
            else { return Ok(None) };
        let Some(evidence) = law.sides[opposite].as_ref() else { return Ok(None) };
        let Ok(count) = usize::try_from(lots) else { return Ok(None) };
        if count > evidence.cost_support.maximum_request_lots {
            return Ok(None);
        }
        work.charge(count.max(1))?;
        // The same cost enclosure used by the execution kernel applies
        // here only if every supported depth outcome covers the full size.
        if evidence.probability.get(..count).is_none_or(|partial| partial.iter().any(|&p| p > 0.0)) {
            return Ok(None);
        }
        let Some(cost) = evidence.cost_support.covered.get(count).copied().flatten() else { return Ok(None) };
        cost
    };
    let (change, _) = economics.pricing.taker_reduction(Some(x), side, lots, cost_ticks)?;
    Ok(Some(change))
}

/// Covered canonical depth at a protective decision, on the reducing side.
/// Its touch can differ from the economic BookTicker BBO.
#[derive(Debug, Clone, Copy, Serialize)]
pub enum ReduceTouch {
    UnusableBook,
    EmptySide,
    PriceAtoms(i64),
}

/// The protective action at a confirmed available position, shared by Core
/// and the disposal policy.
pub(crate) fn reduce_for_available(
    contract: &Contract, side: i8, available: i64, touch: impl FnOnce() -> ReduceTouch,
) -> std::result::Result<(Action, i64), &'static str> {
    let caps = &contract.capabilities;
    let units = contract.units();
    let whole = |quantity: i64| quantity / units.lot * units.lot;
    if whole(available) <= 0 {
        return Err("below_one_lot_or_covered_by_own_orders");
    }
    let mut refused = "no_reduce_capability";
    if caps.reduce_only_limit {
        match touch() {
            ReduceTouch::UnusableBook => refused = "no_usable_book_for_limit_exit",
            ReduceTouch::EmptySide => refused = "no_touch_price_for_limit_exit",
            ReduceTouch::PriceAtoms(price) => {
                let quantity = whole(available.min(contract.limits.max_quantity));
                if quantity > 0 && contract.limits.check(price, quantity, true).is_ok() {
                    return Ok((Action::Reduce {
                        side, lots: quantity / units.lot, limit: Some(price / units.tick),
                    }, quantity));
                }
                refused = "outside_limit_order_rules";
            }
        }
    }
    if caps.reduce_only_market {
        let rules = contract.market_limits.as_ref().ok_or("missing_market_order_rules")?;
        let quantity = whole(available.min(rules.max_quantity));
        if quantity >= rules.min_quantity && quantity % rules.units.lot == 0 {
            return Ok((Action::Reduce { side, lots: quantity / units.lot, limit: None }, quantity));
        }
        refused = "outside_market_order_rules";
    }
    Err(refused)
}

/// The authorized disposal's next action at an observed model state (final
/// design §5.2): the action Core itself would send there, from the same
/// `reduce_for_available` rule, so the terminal value G prices only actions
/// Core executes. Order sides follow the model: 0 buys (a short position),
/// 1 sells (a long one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisposalAction {
    /// Flat: nothing remains to dispose.
    Settled,
    /// Core sends no Reduce at this observation, for this reason (Core's
    /// own refusal code). The position stays exposed until the next
    /// observable trigger; the model must not price a Reduce here.
    Refused(&'static str),
    /// Reduce-only IOC limit at the opposite touch of the observed BBO
    /// (`price_ticks`): it never rests (`touch_limit_fill`).
    TouchLimit { side: usize, lots: u64, price_ticks: i64 },
    /// Reduce-only market order, swept through the disposal depth law.
    Market { side: usize, lots: u64 },
}

/// The disposal action with the whole position available: the model
/// disposal reduces only once no own order or command can still execute
/// (Core subtracts its same-side obligations the same way, and refuses with
/// an opposite one). The touch is the observed economic BBO: the model
/// state carries no other book, and Core's covered depth touch equals it
/// whenever both are current. No BBO is an unusable book for Core too.
pub fn disposal_action(
    contract: &Contract, inventory_lots: i64, economic_bbo_atoms: Option<[i64; 2]>,
) -> crate::Result<DisposalAction> {
    if inventory_lots == 0 {
        return Ok(DisposalAction::Settled);
    }
    let units = contract.units();
    let available = inventory_lots.checked_abs()
        .and_then(|lots| lots.checked_mul(units.lot))
        .ok_or("disposal position overflow")?;
    // Core's sides: positive buys. A long position sells.
    let core_side: i8 = if inventory_lots > 0 { -1 } else { 1 };
    let touch = || match economic_bbo_atoms {
        None => ReduceTouch::UnusableBook,
        Some([bid, ask]) => ReduceTouch::PriceAtoms(if core_side < 0 { bid } else { ask }),
    };
    let side = usize::from(core_side < 0);
    Ok(match reduce_for_available(contract, core_side, available, touch) {
        Err(reason) => DisposalAction::Refused(reason),
        Ok((Action::Reduce { lots, limit, .. }, _)) => {
            let lots = u64::try_from(lots).map_err(|_| "invalid disposal lots")?;
            match limit {
                Some(price_ticks) => DisposalAction::TouchLimit { side, lots, price_ticks },
                None => DisposalAction::Market { side, lots },
            }
        }
        Ok(_) => return Err("the disposal rule produced a non-Reduce action".into()),
    })
}

/// What a touch-limit IOC Reduce does on reaching the venue: one branch of
/// its outcome law (`touch_limit_fill`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchFill {
    /// Lots executed, at the opposite best and, past an improved best, at
    /// the next non-empty level behind it within the limit.
    pub filled_lots: u64,
    /// Σ over filled lots of the distance from the mid X to the execution
    /// price, in ticks: the `cost_ticks` of `Change::Reduction`. A point
    /// when every price is known; an enclosure when lots filled at a level
    /// whose price is known only to lie between the best and the limit.
    /// The official taker fee is added on top by the taker reduction
    /// economics (`EventPricing::taker_reduction`), never omitted.
    pub cost_ticks: Interval,
}

/// The outcome law of a touch-limit IOC at the effect state: `side` 1 sells
/// into the bids, 0 buys from the asks, at `limit_ticks` or better;
/// `touch_lots` are the external lots at the best [bid, ask]. Branches
/// `(probability, fill)` sum to one.
///
/// - The opposite best no longer reaches the limit: nothing fills, all
///   `lots` expire.
/// - It sits at the limit, or improved past it with the order no larger
///   than the best level: f = min(lots, touch lots) at the best.
/// - It improved past the limit (the limit was the best when the order was
///   sent) and the order is larger than the new best level. The prices
///   between the new best and the old best were empty when the best moved
///   (the new best is the first non-empty level), so the depth within the
///   limit is the new best level and, behind it, the next non-empty level,
///   at the latest the old best at the limit. Its external lots D are drawn
///   once from `behind_best`, the law of the level a best reveals when it
///   moves back (the joint event law's touch depth law on that side, the
///   generator's own source of new best levels); the order takes min(rest,
///   D) there and the rest expires — no further levels (a lower bound of
///   the depth: more levels within the limit appear only after repeated
///   improvements). That level's price is known only to lie behind the
///   best and at or before the limit, so its lots cost between one tick
///   past the best and the limit: the branch cost is that enclosure.
///   Successors depend only on the filled lots and the reward is linear in
///   the cost, so branches are merged by filled lots (at most lots + 1),
///   each with its cost enclosure. Admission: the law's support is charged
///   to `work` and its branches' memory reserved before they are built.
///   Only an unavailable law makes this case Unknown.
///
/// Declared: the old best at the limit still holds external lots when the
/// order takes effect. If it was cancelled or taken between the send and
/// the effect, the next non-empty level can lie beyond the limit and the
/// venue fills nothing there, while the model fills up to D lots: the
/// filled lots are overstated (biased toward more disposal), never
/// understated.
///
/// Declared: after the best level is taken the generator's completion
/// draws the new best from the same touch depth law, independently of the
/// level just drawn here, so one depth is drawn twice, as for a market
/// sweep (`reduction_marks`).
pub fn touch_limit_fill(
    side: usize, lots: u64, limit_ticks: i64, economic_bbo_atoms: Option<[i64; 2]>,
    touch_lots: [Option<u64>; 2], tick_atoms: i64,
    behind_best: &dyn Fn() -> crate::Result<Vec<(u64, f64)>>,
    work: &mut dyn super::inventory::SolverWork,
) -> crate::Result<Vec<(f64, TouchFill)>> {
    if side > 1 || lots == 0 || limit_ticks <= 0 || tick_atoms <= 0 {
        return Err("invalid touch-limit reduction".into());
    }
    let [bid, ask] = economic_bbo_atoms.ok_or("Unknown: the touch-limit reduction lacks its economic BBO")?;
    if bid <= 0 || ask <= bid || (ask - bid) % tick_atoms != 0 || bid % tick_atoms != 0 {
        return Err("Unknown: the touch-limit reduction's BBO is off the tick grid".into());
    }
    let limit = limit_ticks.checked_mul(tick_atoms).ok_or("reduction limit overflow")?;
    // Ticks from the best back to the limit: negative when the best no
    // longer reaches it.
    let behind = if side == 1 { (bid - limit) / tick_atoms } else { (limit - ask) / tick_atoms };
    if behind < 0 {
        return Ok(vec![(1.0, TouchFill { filled_lots: 0, cost_ticks: Interval::point(0.0) })]);
    }
    let available = touch_lots[1 - side]
        .ok_or("Unknown: the touch-limit reduction lacks the opposite touch depth")?;
    // A lot at the best is half a spread from X. Work in integer
    // half-ticks until the final outward conversion, including the
    // intervals for levels behind an improved touch.
    let spread = i128::from((ask - bid) / tick_atoms);
    let at_best = lots.min(available);
    let cost = |take: u64, distance: i64| -> crate::Result<Interval> {
        let half_ticks = i128::from(take).checked_mul(2 * i128::from(distance))
            .and_then(|extra| extra.checked_add(i128::from(at_best + take) * spread))
            .ok_or("touch-limit cost overflow")?;
        let bounds = Interval::from_integer(half_ticks);
        Interval::new(bounds.lower * 0.5, bounds.upper * 0.5)
    };
    let rest = lots - at_best;
    if rest == 0 || behind == 0 {
        return Ok(vec![(1.0, TouchFill {
            filled_lots: at_best, cost_ticks: cost(0, 0)?,
        })]);
    }
    let law = behind_best()?;
    work.charge(law.len())?;
    let merged = usize::try_from(rest.saturating_add(1)).unwrap_or(usize::MAX).min(law.len());
    work.reserve(merged.saturating_mul(size_of::<(u64, f64)>() + size_of::<(f64, TouchFill)>()))?;
    let mut by_take: std::collections::BTreeMap<u64, f64> = std::collections::BTreeMap::new();
    for &(depth, share) in &law {
        *by_take.entry(depth.min(rest)).or_insert(0.0) += share;
    }
    by_take.into_iter().map(|(take, probability)| {
        let cost_ticks = cost(take, 1)?.hull(cost(take, behind)?);
        Ok((probability, TouchFill { filled_lots: at_best + take, cost_ticks }))
    }).collect()
}
