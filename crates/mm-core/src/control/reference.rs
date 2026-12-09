//! The frozen reactive reference policy π of the value release (final
//! design §5.3; #407 A2). π reads only what the Trader observes
//! (`Observable`: no latent queue position, command phase or unreported
//! fill) and answers with command intents in relative terms: per side,
//! Keep, Cancel, Amend or Post at the own-side best or a number of ticks
//! inside the spread, with a size. Observation-equivalent states share one
//! decision by construction. An observation without an entry keeps (the
//! legal Wait/Keep baseline, §5.3: the first feasible reference, not the
//! first operating seed).
//!
//! Prices behind the best are not offered: the level a generation joins
//! there is not a coordinate of the model state (its rows would be
//! Unknown), so they are outside the evaluable domain, not a strategy rule.

use super::kernel::generator::{CommandShape, Observable, ReactivePolicy};
use super::kernel::joint_fill::{Change, CommandKind, PendingCommand, RequestedOrder};
use crate::Result;
use crate::joint::control::OrderKey;
use std::collections::BTreeMap;

/// Model identities of the reference's commands and new orders: fixed per
/// side (equal observations give equal states) and above every Core id.
pub(crate) const REFERENCE_ORDER_IDS: [u64; 2] = [u64::MAX - 10, u64::MAX - 11];
pub(crate) const REFERENCE_COMMAND_IDS: [u64; 2] = [u64::MAX - 20, u64::MAX - 21];

/// One side's relative command. `improve_ticks` counts ticks inside the
/// spread from the own-side best (0: at the best).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) enum RelativeCommand {
    Post { side: usize, improve_ticks: i64, lots: u64 },
    Cancel { side: usize },
    Amend { side: usize, improve_ticks: i64, lots: u64 },
}

impl RelativeCommand {
    pub(crate) fn side(self) -> usize {
        match self {
            Self::Post { side, .. } | Self::Cancel { side } | Self::Amend { side, .. } => side,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct SideView {
    /// The order the Trader sees: ticks inside the best (negative: behind
    /// it) and remaining lots.
    pub order: Option<(i64, u64)>,
    pub in_flight: Option<CommandShape>,
    pub waiting: Option<CommandShape>,
}

/// What π reads: the observation in relative terms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct DecisionKey {
    pub condition: usize,
    pub inventory: i64,
    pub spread_ticks: i64,
    pub touch_lots: [Option<u64>; 2],
    pub sides: [SideView; 2],
}

fn shape(kind: CommandKind) -> CommandShape {
    match kind {
        CommandKind::Post => CommandShape::Post,
        CommandKind::Cancel => CommandShape::Cancel,
        CommandKind::Amend { .. } => CommandShape::Amend,
        CommandKind::Reduce => CommandShape::Reduce,
    }
}

/// The own-side best in ticks.
fn best_ticks(observed: &Observable, tick_atoms: i64) -> Result<[i64; 2]> {
    let bbo = observed.economic_bbo_atoms.ok_or("Unknown: no identified BBO at a decision")?;
    if tick_atoms <= 0 || bbo.iter().any(|atoms| atoms % tick_atoms != 0) {
        return Err("BBO is not on the tick grid".into());
    }
    Ok(bbo.map(|atoms| atoms / tick_atoms))
}

impl DecisionKey {
    pub(crate) fn of(observed: &Observable, tick_atoms: i64) -> Result<Self> {
        let best = best_ticks(observed, tick_atoms)?;
        let sides = std::array::from_fn(|side| SideView {
            order: observed.orders[side].map(|order| {
                let inside = if side == 0 { order.price_ticks - best[0] } else { best[1] - order.price_ticks };
                (inside, order.remaining)
            }),
            in_flight: observed.in_flight[side].map(|command| shape(command.kind)),
            waiting: observed.waiting[side].map(|waiting| shape(waiting.command.kind)),
        });
        Ok(Self {
            condition: observed.condition,
            inventory: observed.inventory,
            spread_ticks: best[1] - best[0],
            touch_lots: observed.touch_lots,
            sides,
        })
    }
}

/// The price of a relative command on `side`.
fn price(best: [i64; 2], side: usize, improve_ticks: i64) -> Result<i64> {
    let price = if side == 0 { best[0] + improve_ticks } else { best[1] - improve_ticks };
    let crosses = if side == 0 { price >= best[1] } else { price <= best[0] };
    if improve_ticks < 0 || crosses || price <= 0 {
        return Err("relative command leaves the passive domain".into());
    }
    Ok(price)
}

/// The command intents of a relative plan at an observation, as model
/// Send changes.
pub(crate) fn materialize(observed: &Observable, plan: &[RelativeCommand], tick_atoms: i64) -> Result<Vec<Change>> {
    let best = best_ticks(observed, tick_atoms)?;
    plan.iter().map(|&command| {
        let side = command.side();
        if observed.in_flight[side].is_some() || observed.waiting[side].is_some() {
            return Err("a reference command on a side with a command outstanding".into());
        }
        let pending = match command {
            RelativeCommand::Post { improve_ticks, lots, .. } => {
                if observed.orders[side].is_some() || lots == 0 {
                    return Err("a reference Post on a side with a working order".into());
                }
                PendingCommand {
                    id: REFERENCE_COMMAND_IDS[side],
                    kind: CommandKind::Post,
                    key: OrderKey { id: REFERENCE_ORDER_IDS[side], generation: 1 },
                    replacement: Some(RequestedOrder { price_ticks: price(best, side, improve_ticks)?, lots }),
                }
            }
            RelativeCommand::Cancel { .. } => {
                let order = observed.orders[side].ok_or("a reference Cancel with no order")?;
                PendingCommand { id: REFERENCE_COMMAND_IDS[side], kind: CommandKind::Cancel, key: order.key, replacement: None }
            }
            RelativeCommand::Amend { improve_ticks, lots, .. } => {
                let order = observed.orders[side].ok_or("a reference Amend with no order")?;
                PendingCommand {
                    id: REFERENCE_COMMAND_IDS[side],
                    kind: CommandKind::Amend { previous_generation: order.key.generation },
                    key: OrderKey { id: order.key.id, generation: order.key.generation + 1 },
                    replacement: Some(RequestedOrder { price_ticks: price(best, side, improve_ticks)?, lots }),
                }
            }
        };
        Ok(Change::Send { side, command: pending })
    }).collect()
}

/// π: decisions by observation; Keep where none.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ReferencePolicy {
    pub tick_atoms: i64,
    pub decisions: BTreeMap<DecisionKey, Vec<RelativeCommand>>,
}

impl ReactivePolicy for ReferencePolicy {
    fn react(&self, observed: &Observable) -> Result<Vec<Change>> {
        if self.decisions.is_empty() || observed.economic_bbo_atoms.is_none() {
            return Ok(Vec::new());
        }
        match self.decisions.get(&DecisionKey::of(observed, self.tick_atoms)?) {
            Some(plan) => materialize(observed, plan, self.tick_atoms),
            None => Ok(Vec::new()),
        }
    }
}

/// The legal domain of a decision in relative terms: which sides may
/// quote, and the largest absolute inventory the mandate authorizes (each
/// side's size keeps every reachable position inside it, counting the
/// other side's working and in-flight lots).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Domain {
    pub quote_sides: [bool; 2],
    pub maximum_inventory_lots: u64,
}

/// Every legal joint relative plan at an observation (direct enumeration,
/// §2 A3): per side Keep, Cancel or Amend of the seen order, or Post when
/// none works, at the best or inside the spread, with every size the
/// domain allows. The empty plan (Keep both) is first.
pub(crate) fn candidates(observed: &Observable, domain: &Domain, tick_atoms: i64) -> Result<Vec<Vec<RelativeCommand>>> {
    let best = best_ticks(observed, tick_atoms)?;
    let spread = best[1] - best[0];
    let inventory = i128::from(observed.inventory);
    let maximum = i128::from(domain.maximum_inventory_lots);
    let side_options = |side: usize| -> Vec<Option<RelativeCommand>> {
        let mut options = vec![None];
        if observed.in_flight[side].is_some() || observed.waiting[side].is_some() {
            return options;
        }
        // Lots this side may hold working: buying raises the position.
        let room = if side == 0 { maximum - inventory } else { maximum + inventory };
        let room = u64::try_from(room.max(0)).unwrap_or(0);
        let sizes = 1..=room;
        match observed.orders[side] {
            Some(_) => {
                options.push(Some(RelativeCommand::Cancel { side }));
                if domain.quote_sides[side] {
                    for improve_ticks in 0..spread {
                        for lots in sizes.clone() {
                            options.push(Some(RelativeCommand::Amend { side, improve_ticks, lots }));
                        }
                    }
                }
            }
            None if domain.quote_sides[side] => {
                for improve_ticks in 0..spread {
                    for lots in sizes.clone() {
                        options.push(Some(RelativeCommand::Post { side, improve_ticks, lots }));
                    }
                }
            }
            None => {}
        }
        options
    };
    let (bids, asks) = (side_options(0), side_options(1));
    let mut plans = Vec::with_capacity(bids.len() * asks.len());
    for bid in &bids {
        for ask in &asks {
            // Two orders on one price level would cross the passive domain.
            if let (Some(bid), Some(ask)) = (bid, ask)
                && let (Some(bid_price), Some(ask_price)) = (target_price(observed, best, *bid), target_price(observed, best, *ask))
                && bid_price >= ask_price
            {
                continue;
            }
            plans.push(bid.iter().chain(ask.iter()).copied().collect());
        }
    }
    Ok(plans)
}

fn target_price(_observed: &Observable, best: [i64; 2], command: RelativeCommand) -> Option<i64> {
    match command {
        RelativeCommand::Post { side, improve_ticks, .. } | RelativeCommand::Amend { side, improve_ticks, .. } => {
            price(best, side, improve_ticks).ok()
        }
        RelativeCommand::Cancel { .. } => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::joint_fill::Order;

    fn observed(orders: [Option<Order>; 2]) -> Observable {
        Observable {
            condition: 0, inventory: 1, economic_bbo_atoms: Some([100, 103]), touch_lots: [Some(4), Some(2)], own_level: [None; 2],
            official_mark_exact_atoms: None, orders, in_flight: [None; 2], waiting: [None; 2],
        }
    }

    /// Spread 3: Post at the best or 1–2 ticks inside; the inventory limit
    /// 2 leaves 1 lot of bid room and 3 of ask room at inventory 1; bid and
    /// ask on one price are excluded; the policy materializes the stored
    /// decision and keeps elsewhere.
    #[test]
    fn candidates_cover_the_legal_relative_domain() {
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 2 };
        let plans = candidates(&observed([None, None]), &domain, 1).unwrap();
        assert_eq!(plans[0], Vec::new());
        // Bid: keep or 100/101/102 × 1 lot; ask: keep or 103/102/101 × 3
        // sizes. Of the 27 two-sided pairs, bid ≥ ask excludes 101/101,
        // 102/102 and 102/101 (3 sizes each): 18 remain.
        let two_sided = plans.iter().filter(|plan| plan.len() == 2).count();
        assert_eq!((plans.len(), two_sided), (1 + 3 + 9 + 18, 18));
        let order = Order { key: OrderKey { id: 5, generation: 2 }, price_ticks: 100, ahead: 3, remaining: 1 };
        let seen = observed([Some(order), None]);
        let key = DecisionKey::of(&seen, 1).unwrap();
        assert_eq!(key.sides[0].order, Some((0, 1)));
        let mut policy = ReferencePolicy { tick_atoms: 1, decisions: BTreeMap::new() };
        policy.decisions.insert(key, vec![RelativeCommand::Amend { side: 0, improve_ticks: 1, lots: 1 }]);
        let changes = policy.react(&seen).unwrap();
        assert!(matches!(changes.as_slice(), [Change::Send { side: 0, command }]
            if command.key == OrderKey { id: 5, generation: 3 } && command.replacement.unwrap().price_ticks == 101));
        assert!(policy.react(&observed([None, None])).unwrap().is_empty());
    }
}
