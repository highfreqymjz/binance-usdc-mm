//! Protective reduction at a confirmed position (final design §5.2): the
//! authorized disposal's Reduce, shared by Core and the disposal policy of
//! the value release. The terminal value G itself is solved on the one joint
//! generator by the release (`release.rs`); no separate terminal path
//! evaluator exists.
use crate::{contracts::Contract, joint::control::Action};
use serde::Serialize;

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
    /// Lots executed, at the opposite best and the levels behind it up to
    /// the limit, in price priority.
    pub filled_lots: u64,
    /// Lots the venue expires at once (IOC never rests). They stay in the
    /// position; the disposal acts on them again only after the next
    /// observable trigger (this Reduce's own report, a fill report or a
    /// market event), with the touch current then (`disposal_action`).
    pub expired_lots: u64,
    /// Σ over filled lots of the distance from the mid X to the execution
    /// price, in ticks: the `cost_ticks` of `Change::Reduction`. The
    /// official taker fee is added on top by the taker reduction economics
    /// (`EventPricing::taker_reduction`: −q·cost·tick − taker fee), never omitted.
    pub cost_ticks: f64,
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
/// - It improved past the limit and the order is larger than the best
///   level: the venue fills in price priority through every price level
///   from the best to the limit. The levels behind the best are not state
///   coordinates; each one's external lots are drawn from `behind_best`,
///   the law of the level a best reveals when it moves back (the joint
///   event law's touch depth law on that side, the same source the new
///   best levels of the generator use), each level independently (a
///   declared approximation: a tick level the law gives no empty mass is
///   never empty, so the depth up to the limit may be overstated). The
///   order fills level by level until it is done; what the levels down to
///   the limit lack expires. Each branch expansion is charged to `work`.
///   Only an unavailable law makes the improved case Unknown.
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
        return Err("invalid economic BBO for a touch-limit reduction".into());
    }
    let limit = limit_ticks.checked_mul(tick_atoms).ok_or("reduction limit overflow")?;
    // Price levels strictly behind the best down (sells) or up (buys) to
    // the limit, inclusive of the limit.
    let behind = if side == 1 { (bid - limit) / tick_atoms } else { (limit - ask) / tick_atoms };
    if behind < 0 {
        return Ok(vec![(1.0, TouchFill { filled_lots: 0, expired_lots: lots, cost_ticks: 0.0 })]);
    }
    let available = touch_lots[1 - side]
        .ok_or("Unknown: the touch-limit reduction lacks the opposite touch depth")?;
    // Costs in half ticks: a lot at the best is half a spread from X, one
    // `k` levels behind it k ticks more.
    // Half a spread, in half ticks, is the spread in ticks.
    let spread_half_ticks = u64::try_from((ask - bid) / tick_atoms).map_err(|_| "invalid spread")?;
    let at_best = lots.min(available);
    let mut branches: std::collections::BTreeMap<(u64, u64), f64> = std::collections::BTreeMap::new();
    branches.insert((at_best, at_best * spread_half_ticks), 1.0);
    if lots > at_best && behind > 0 {
        let law = behind_best()?;
        for level in 1..=behind as u64 {
            let level_half_ticks = spread_half_ticks + 2 * level;
            let mut next = std::collections::BTreeMap::new();
            for (&(filled, cost), &probability) in &branches {
                if filled == lots {
                    *next.entry((filled, cost)).or_insert(0.0) += probability;
                    continue;
                }
                work.charge(law.len())?;
                for &(depth, share) in &law {
                    let take = depth.min(lots - filled);
                    *next.entry((filled + take, cost + take * level_half_ticks)).or_insert(0.0) += probability * share;
                }
            }
            branches = next;
        }
    }
    Ok(branches.into_iter().map(|((filled, cost), probability)| (probability, TouchFill {
        filled_lots: filled, expired_lots: lots - filled, cost_ticks: cost as f64 / 2.0,
    })).collect())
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

    /// Sell 3 at the bid 100 with 2 external lots there, ask 102: 2 fill
    /// at 100 (1 tick below X = 101 each, cost 2 ticks), 1 expires. A bid
    /// that fell below the limit fills nothing; one that improved fills the
    /// touch alone when the order fits in it. None of these reads the law
    /// of the levels behind the best.
    #[test]
    fn a_touch_ioc_fills_the_touch_and_expires_the_rest() {
        let touch = [Some(2), Some(5)];
        let work = &mut usize::MAX.clone();
        let fill = |side, lots, limit, bbo, touch| touch_limit_fill(side, lots, limit, bbo, touch, 1, &no_law, &mut usize::MAX.clone());
        assert_eq!(one(fill(1, 3, 100, Some([100, 102]), touch)), TouchFill { filled_lots: 2, expired_lots: 1, cost_ticks: 2.0 });
        assert_eq!(one(fill(0, 3, 102, Some([100, 102]), touch)), TouchFill { filled_lots: 3, expired_lots: 0, cost_ticks: 3.0 });
        assert_eq!(one(fill(1, 3, 100, Some([99, 101]), touch)), TouchFill { filled_lots: 0, expired_lots: 3, cost_ticks: 0.0 });
        assert_eq!(one(fill(1, 2, 100, Some([101, 103]), touch)), TouchFill { filled_lots: 2, expired_lots: 0, cost_ticks: 2.0 });
        // An improved best smaller than the order needs the law behind it:
        // without one, Unknown.
        assert!(fill(1, 3, 100, Some([101, 103]), touch).unwrap_err().to_string().starts_with("Unknown"));
        assert!(fill(1, 3, 100, Some([100, 102]), [None, Some(5)]).unwrap_err().to_string().starts_with("Unknown"));
        assert!(touch_limit_fill(1, 3, 100, None, touch, 1, &no_law, work).is_err());
    }

    /// The bid improved from the limit 100 to 101 (ask 103, X = 102) with
    /// one external lot there, and the reduction sells 3: 1 fills at 101
    /// (1 tick from X), and the level at 100 (2 ticks from X) is drawn from
    /// the law of the level behind the best, 1 or 3 lots with equal mass.
    /// Depth 1: 2 filled, cost 1 + 2 = 3 ticks, 1 expires. Depth 3: all 3
    /// filled, cost 1 + 2·2 = 5 ticks. The branches carry the law's mass,
    /// summing to one; the expansion is charged to the work budget.
    #[test]
    fn an_improved_best_fills_level_by_level_to_the_limit() {
        let behind = || -> crate::Result<Vec<(u64, f64)>> { Ok(vec![(1, 0.5), (3, 0.5)]) };
        let work = &mut 1_000usize;
        let branches = touch_limit_fill(1, 3, 100, Some([101, 103]), [Some(1), Some(5)], 1, &behind, work).unwrap();
        assert_eq!(branches, vec![
            (0.5, TouchFill { filled_lots: 2, expired_lots: 1, cost_ticks: 3.0 }),
            (0.5, TouchFill { filled_lots: 3, expired_lots: 0, cost_ticks: 5.0 }),
        ]);
        assert_eq!(*work, 1_000 - 2);
        // Two levels behind (limit 99): a branch already done stays done.
        let branches = touch_limit_fill(1, 3, 99, Some([101, 103]), [Some(1), Some(5)], 1, &behind, &mut usize::MAX.clone()).unwrap();
        let total: f64 = branches.iter().map(|(probability, _)| probability).sum();
        assert!((total - 1.0).abs() < 1e-12);
        // Depth 1 at 100, then the last lot at 99 whatever its depth:
        // 3 filled, 1 + 2 + 3 = 6 ticks, mass 1/2; depth 3 at 100: 5 ticks.
        assert_eq!(branches, vec![
            (0.5, TouchFill { filled_lots: 3, expired_lots: 0, cost_ticks: 5.0 }),
            (0.5, TouchFill { filled_lots: 3, expired_lots: 0, cost_ticks: 6.0 }),
        ]);
        // A budget that cannot pay for the expansion refuses it.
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
            &[vec![(flat, 1.0)], vec![(held, 1.0)], vec![(unmarked, 1.0)]], &contract, rate, &unweighted(),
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
        let (cash, _) = funding_jump(&[vec![(short, 1.0)]], &contract, rate, &unweighted()).unwrap();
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
        let waiting = DeferredCommand { command: post, after_ack: [9, 0, 0] };
        let changes = policy.react(&observed(2, [None, None], [Some(cancel), None], [Some(waiting), None])).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Abandon { side: 0, command: 11 }]));
    }
}
