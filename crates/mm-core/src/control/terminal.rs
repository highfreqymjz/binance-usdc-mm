//! Protective reduction at a confirmed position (final design §5.2): the
//! authorized disposal's Reduce, shared by Core and the disposal policy of
//! the value release. The terminal value G itself is solved on the one joint
//! generator by the release (`release.rs`); no separate terminal path
//! evaluator exists.
use super::{
    interval::Interval,
    kernel::{generator::{ModelState, WealthKey}, joint_fill::{CommandKind, State}},
};

use crate::{contracts::Contract, joint::control::Action};
use serde::Serialize;

/// The venue position is flat and no unresolved command can create
/// inventory. Receipts and reports remain operational obligations, but
/// their already executed economics are in the state's wealth.
pub(super) fn wealth_is_final(state: &State) -> bool {
    state.inventory == 0 && !has_opening_obligation(state)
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
    if state.wealth.is_none() || !wealth_is_final(&state.core) {
        return state;
    }
    let core = State {
        market: 0,
        economic_bbo_atoms: None,
        touch_lots: [None; 2],
        own_level: [None; 2],
        official_mark_exact_atoms: None,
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
        core,
        phase: [0; 2],
        wealth: Some(WealthKey::UNIT),
        funding_cursor: state.funding_cursor,
    }
}

/// At the valuation cutoff, price the remaining position against an
/// executable touch or sweep covering the full quantity. This marks the
/// residual liability at that instant. Actual execution follows its clock.
pub(super) fn covered_closeout(
    state: &ModelState, contract: &Contract, economics: &super::kernel::generator::RowEconomics<'_>,
    cutoff_ns: u64, sweep: Option<&super::model::DisposalDepthLaw>,
    work: &mut dyn super::inventory::SolverWork,
) -> crate::Result<Option<Interval>> {
    let Some(wealth) = state.wealth else { return Ok(None) };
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
    match super::reward::log_wealth_transition(wealth.interval(), change) {
        Ok((_, utility)) => Ok(Some(utility)),
        Err(reason) if reason.starts_with("Unknown") => Ok(None),
        Err(reason) => Err(reason),
    }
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
    /// Lots the venue expires at once (IOC never rests). They stay in the
    /// position; the disposal acts on them again only after the next
    /// observable trigger (this Reduce's own report, a fill report or a
    /// market event), with the touch current then (`disposal_action`).
    pub expired_lots: u64,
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
        return Ok(vec![(1.0, TouchFill { filled_lots: 0, expired_lots: lots, cost_ticks: Interval::point(0.0) })]);
    }
    let available = touch_lots[1 - side]
        .ok_or("Unknown: the touch-limit reduction lacks the opposite touch depth")?;
    // A lot at the best is half a spread from X.
    let half_spread = (ask - bid) as f64 / (2.0 * tick_atoms as f64);
    let at_best = lots.min(available);
    let best_cost = at_best as f64 * half_spread;
    let rest = lots - at_best;
    if rest == 0 || behind == 0 {
        return Ok(vec![(1.0, TouchFill {
            filled_lots: at_best, expired_lots: rest, cost_ticks: Interval::point(best_cost),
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
    let behind = behind as f64;
    by_take.into_iter().map(|(take, probability)| {
        let cost = Interval::new(
            best_cost + take as f64 * (half_spread + 1.0),
            best_cost + take as f64 * (half_spread + behind),
        )?;
        Ok((probability, TouchFill { filled_lots: at_best + take, expired_lots: rest - take, cost_ticks: cost }))
    }).collect()
}

#[cfg(test)]
mod disposal_rule_tests {
    //! The model disposal acts exactly as Core: same rule, same sizes,
    //! same refusals; a touch IOC fills only the touch and expires the rest;
    //! its economics carry the official taker fee.
    use super::*;
    use crate::control::{
        kernel::joint_fill::{EventPricing, tests::test_contract},
        reward::{EconomicPrice, MakerFee},
    };

    #[test]
    fn the_model_disposal_is_the_reduce_core_sends() {
        let contract = test_contract();
        let bbo = Some([100, 102]);
        // Long 3 sells at the bid, short 2 buys at the ask: as Core does.
        assert_eq!(disposal_action(&contract, 3, bbo).unwrap(),
            DisposalAction::TouchLimit { side: 1, lots: 3, price_ticks: 100 });
        assert_eq!(disposal_action(&contract, -2, bbo).unwrap(),
            DisposalAction::TouchLimit { side: 0, lots: 2, price_ticks: 102 });
        let (core, quantity) = reduce_for_available(&contract, -1, 3, || ReduceTouch::PriceAtoms(100)).unwrap();
        assert_eq!((core, quantity), (Action::Reduce { side: -1, lots: 3, limit: Some(100) }, 3));
        // Core caps one Reduce at the venue's maximum quantity (10): the
        // rest waits for the next observable trigger, never one full sweep.
        assert_eq!(disposal_action(&contract, 15, bbo).unwrap(),
            DisposalAction::TouchLimit { side: 1, lots: 10, price_ticks: 100 });
        assert_eq!(disposal_action(&contract, 0, None).unwrap(), DisposalAction::Settled);
        // No BBO: Core cannot place the limit exit. With market capability
        // but no market rules Core refuses; without market capability too.
        assert_eq!(disposal_action(&contract, 3, None).unwrap(), DisposalAction::Refused("missing_market_order_rules"));
        let mut limit_only = test_contract();
        limit_only.capabilities.reduce_only_market = false;
        assert_eq!(disposal_action(&limit_only, 3, None).unwrap(),
            DisposalAction::Refused("no_usable_book_for_limit_exit"));
        // Market-only capability with market rules: a market Reduce.
        let mut market_only = test_contract();
        market_only.capabilities.reduce_only_limit = false;
        market_only.market_limits = Some(market_only.limits.clone());
        assert_eq!(disposal_action(&market_only, 3, bbo).unwrap(), DisposalAction::Market { side: 1, lots: 3 });
    }

    fn no_law() -> crate::Result<Vec<(u64, f64)>> {
        Err("Unknown: no touch depth law".into())
    }

    fn one(branches: crate::Result<Vec<(f64, TouchFill)>>) -> TouchFill {
        let branches = branches.unwrap();
        assert_eq!(branches.len(), 1, "{branches:?}");
        assert_eq!(branches[0].0, 1.0);
        branches[0].1
    }

    fn point(filled_lots: u64, expired_lots: u64, cost: f64) -> TouchFill {
        TouchFill { filled_lots, expired_lots, cost_ticks: Interval::point(cost) }
    }

    /// Sell 3 at the bid 100 with 2 external lots there, ask 102: 2 fill
    /// at 100 (1 tick below X = 101 each, cost 2 ticks), 1 expires. A bid
    /// that fell below the limit fills nothing; one that improved fills the
    /// touch alone when the order fits in it. None of these reads the law
    /// of the level behind the best.
    #[test]
    fn a_touch_ioc_fills_the_touch_and_expires_the_rest() {
        let touch = [Some(2), Some(5)];
        let work = &mut usize::MAX.clone();
        let fill = |side, lots, limit, bbo, touch| touch_limit_fill(side, lots, limit, bbo, touch, 1, &no_law, &mut usize::MAX.clone());
        assert_eq!(one(fill(1, 3, 100, Some([100, 102]), touch)), point(2, 1, 2.0));
        assert_eq!(one(fill(0, 3, 102, Some([100, 102]), touch)), point(3, 0, 3.0));
        assert_eq!(one(fill(1, 3, 100, Some([99, 101]), touch)), point(0, 3, 0.0));
        assert_eq!(one(fill(1, 2, 100, Some([101, 103]), touch)), point(2, 0, 2.0));
        // An improved best smaller than the order needs the law behind it:
        // without one, Unknown; so is a BBO off the tick grid.
        assert!(fill(1, 3, 100, Some([101, 103]), touch).unwrap_err().to_string().starts_with("Unknown"));
        assert!(fill(1, 3, 100, Some([100, 102]), [None, Some(5)]).unwrap_err().to_string().starts_with("Unknown"));
        assert!(touch_limit_fill(1, 3, 100, Some([100, 102]), touch, 2, &no_law, work).unwrap_err().to_string().starts_with("Unknown"));
        assert!(touch_limit_fill(1, 3, 100, None, touch, 1, &no_law, work).is_err());
    }

    /// The bid improved past the limit with one external lot at the new
    /// best, ask 103 (X = 102); the reduction sells 3. The next non-empty
    /// level behind the best is drawn once (1 or 3 lots, equal mass) and
    /// nothing deeper: at most 1 + D lots fill. Its price lies one tick
    /// behind the best at best and at the limit at worst, so the cost is an
    /// enclosure with the limit as one end. Limit 100 (one tick behind):
    /// D = 1 → 2 filled at 1 + 2 = 3 ticks; D = 3 → 3 filled at 1 + 2·2 = 5.
    /// Limit 99 (two ticks): D = 1 → [1 + 2, 1 + 3] = [3, 4]; D = 3 → 2 more
    /// lots, [1 + 2·2, 1 + 2·3] = [5, 7]. At most lots + 1 branches; the
    /// law's support is charged to the work budget.
    #[test]
    fn an_improved_best_fills_the_next_level_once_with_a_cost_enclosure() {
        let behind = || -> crate::Result<Vec<(u64, f64)>> { Ok(vec![(1, 0.5), (3, 0.5)]) };
        let work = &mut 1_000usize;
        let branches = touch_limit_fill(1, 3, 100, Some([101, 103]), [Some(1), Some(5)], 1, &behind, work).unwrap();
        assert_eq!(branches, vec![(0.5, point(2, 1, 3.0)), (0.5, point(3, 0, 5.0))]);
        assert_eq!(*work, 1_000 - 2);
        let branches = touch_limit_fill(1, 3, 99, Some([101, 103]), [Some(1), Some(5)], 1, &behind, &mut usize::MAX.clone()).unwrap();
        assert_eq!(branches, vec![
            (0.5, TouchFill { filled_lots: 2, expired_lots: 1, cost_ticks: Interval::new(3.0, 4.0).unwrap() }),
            (0.5, TouchFill { filled_lots: 3, expired_lots: 0, cost_ticks: Interval::new(5.0, 7.0).unwrap() }),
        ]);
        // Depths beyond the rest merge: many law atoms, at most rest + 1 branches.
        let wide = || -> crate::Result<Vec<(u64, f64)>> { Ok((1..=10).map(|depth| (depth, 0.1)).collect()) };
        let branches = touch_limit_fill(1, 3, 99, Some([101, 103]), [Some(1), Some(5)], 1, &wide, &mut usize::MAX.clone()).unwrap();
        assert_eq!(branches.len(), 2);
        assert!((branches.iter().map(|(probability, _)| probability).sum::<f64>() - 1.0).abs() < 1e-12);
        assert!((branches[1].0 - 0.9).abs() < 1e-12 && branches[1].1.filled_lots == 3);
        // A budget that cannot pay for the law's support refuses it.
        assert!(touch_limit_fill(1, 3, 100, Some([101, 103]), [Some(1), Some(5)], 1, &behind, &mut 1usize).is_err());
    }

    /// The filled touch lots priced by the production taker reduction:
    /// 2 lots 1 tick under X = 101 (−0.02 USDC) and the official 10 bp
    /// taker fee on 2.00 USDC of notional (0.002, rounded to the cent).
    #[test]
    fn the_touch_reduction_pays_the_taker_fee() {
        let contract = test_contract();
        let pricing = EventPricing {
            contract: &contract,
            maker_fee: MakerFee::new(&contract, 1_000_000).unwrap(),
            taker_fee: Some(MakerFee::taker(&contract, 1_000_000).unwrap()),
        };
        let fill = one(touch_limit_fill(1, 3, 100, Some([100, 102]), [Some(2), Some(5)], 1, &no_law, &mut usize::MAX.clone()));
        let x = Some(EconomicPrice::from_bbo_atoms(100, 102).unwrap());
        let (profit, _) = pricing.taker_reduction(x, 1, fill.filled_lots, fill.cost_ticks).unwrap();
        let fee = MakerFee::taker(&contract, 1_000_000).unwrap().official_execution(100, 2).unwrap();
        assert!(fee.upper > 0.0);
        assert!(profit.upper <= -0.02 - fee.lower + 1e-12, "{profit:?} {fee:?}");
        assert!(profit.lower >= -0.02 - fee.upper - 0.01 - 1e-12, "{profit:?}");
    }
}

#[cfg(test)]
mod tests {
    //! #410 counterexamples on the production terminal primitives
    //! (`release.rs`): one ordinary Funding settlement booked once, settled
    //! remainder zero and unsettled remainder not zero, and pending or
    //! overlapping obligations kept by the disposal policy.
    use crate::control::{
        interval::Interval,
        kernel::{
            generator::{JointRows, Observable, ReactivePolicy, tests::base},
            joint_fill::{Change, CommandKind, DeferredCommand, Order, PendingCommand, tests::test_contract},
        },
        release::{DisposalPolicy, funding_jump, settle_until_flat},
        reward::OperatingConstraints,
    };
    use crate::joint::control::OrderKey;

    fn unweighted() -> OperatingConstraints {
        OperatingConstraints { running_risk: 0.0, resources: vec![0.0, 0.0] }
    }

    /// Disposal rows: row 0 settled (flat, no duty), row 1 holding two lots
    /// that settles at rate 2 paying −3/s (fees, risk and requests of the
    /// authorized disposal).
    fn disposal_rows() -> JointRows {
        JointRows::from_csr(vec![0, 0, 1], vec![0], vec![2.0], vec![Interval::point(0.0), Interval::point(-3.0)])
            .unwrap()
    }

    /// One ordinary settlement as the calendar jump of the value:
    /// V(t_f⁻) = −u q M f + V(t_f⁺) with each row its own successor, so the
    /// jump books the cash once and clears no state. (Which segment a
    /// settlement at exactly T belongs to is the half-open (start, end] of
    /// `publication::propagate`, A2's, not exercised here.) Flat: no cash and G = 0 (nothing left after
    /// booked wealth). Two lots at M = 100, f = 1 bp: −2.00 × 10⁻⁴ = −0.0002,
    /// and the unsettled remainder G₁ = −3/2 is not replaced by zero. A held
    /// point without a Mark has no value (Unknown), never zero cash.
    #[test]
    fn a_funding_jump_books_each_settlement_once_on_the_terminal_value() {
        let contract = test_contract();
        let flat = base();
        let mut held = base();
        held.core.inventory = 2;
        let mut unmarked = held.clone();
        unmarked.core.official_mark_exact_atoms = None;
        let rate = Interval::point(1e-4);
        let (cash, successors) = funding_jump(
            &[vec![(flat, 1.0)], vec![(held, 1.0)], vec![(unmarked, 1.0)]], &contract, rate, 0, &unweighted(),
        ).unwrap();
        assert_eq!(cash[0], Interval::point(0.0));
        assert!((cash[1].lower + 0.0002).abs() < 1e-12 && (cash[1].upper + 0.0002).abs() < 1e-12, "{:?}", cash[1]);
        assert!(cash[2].lower.is_infinite() && cash[2].upper.is_infinite());
        assert_eq!(successors, vec![vec![(0, 1.0)], vec![(1, 1.0)], vec![(2, 1.0)]]);

        let g = settle_until_flat(&disposal_rows(), &[true, false], 1e-9, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(g.values[0], 0.0);
        assert!((g.values[1] + 1.5).abs() <= g.span_error);
        let before_settlement = [cash[0].lower + g.values[0], cash[1].lower + g.values[1]];
        assert_eq!(before_settlement[0], 0.0);
        assert!((before_settlement[1] + 1.5002).abs() <= g.span_error + 1e-12);
        // A short position receives the same settlement.
        let mut short = base();
        short.core.inventory = -2;
        let (cash, _) = funding_jump(&[vec![(short, 1.0)]], &contract, rate, 0, &unweighted()).unwrap();
        assert!((cash[0].lower - 0.0002).abs() < 1e-12);
    }

    /// Pending and overlapping obligations survive T: a side whose Cancel
    /// is in flight (its order hidden from the observation while the command
    /// is unresolved) gets no second command, no Reduce is sent while an
    /// order or command can still execute on either side, and a held
    /// ordinary intent is abandoned rather than sent.
    #[test]
    fn disposal_keeps_pending_and_overlapping_obligations() {
        let order = Order { key: OrderKey { id: 4, generation: 2 }, price_ticks: 100, ahead: 0, remaining: 1 };
        let cancel = PendingCommand { id: 9, kind: CommandKind::Cancel, key: order.key, replacement: None };
        let contract = test_contract();
        let policy = DisposalPolicy { contract: &contract };
        let observed = |inventory, orders, in_flight, waiting| Observable {
            condition: 0, inventory, economic_bbo_atoms: Some([100, 101]), touch_lots: [None; 2],
            own_level: [None; 2], official_mark_exact_atoms: None, orders, in_flight, waiting,
            ahead_bound: [None; 2], reducing: false, own_remaining: [None; 2],
        };
        // Cancel in flight on the bid, a fill still possible: wait for it.
        let changes = policy.react(&observed(2, [None, None], [Some(cancel), None], [None; 2])).unwrap();
        assert!(changes.is_empty(), "{changes:?}");
        // The other side's working order is cancelled; still no Reduce.
        let ask = Order { key: OrderKey { id: 5, generation: 1 }, price_ticks: 101, ..order };
        let changes = policy.react(&observed(2, [None, Some(ask)], [Some(cancel), None], [None; 2])).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Send { side: 1, command }]
            if command.kind == CommandKind::Cancel && command.key == ask.key));
        // A held ordinary intent cannot become a venue order after T.
        let post = PendingCommand { id: 11, kind: CommandKind::Post, key: OrderKey { id: 6, generation: 1 }, replacement: None };
        let waiting = DeferredCommand { command: post };
        let changes = policy.react(&observed(2, [None, None], [Some(cancel), None], [Some(waiting), None])).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Abandon { side: 0, command: 11 }]));
    }
}
