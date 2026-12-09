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
//! At a real cut, deeper quotes use observed depth inside the covered
//! book at distances supported by the conditional queue law.

use super::inventory::SolverWork;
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
/// spread from the own-side best (0: at the best; negative: behind it).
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
    /// The minimal observable policy memory: per side, the bound on the
    /// lots ahead of the order the Trader sees (`Observable::ahead_bound`).
    /// Observations that differ in it are different decision states.
    pub ahead_bound: [Option<u64>; 2],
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
    if tick_atoms <= 0 || bbo[0] <= 0 || bbo[0] >= bbo[1] || bbo.iter().any(|atoms| atoms % tick_atoms != 0) {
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
            ahead_bound: observed.ahead_bound,
        })
    }
}

/// The price of a relative command on `side`.
fn price(best: [i64; 2], side: usize, improve_ticks: i64) -> Result<i64> {
    let price = if side == 0 {
        best[0].checked_add(improve_ticks)
    } else {
        best[1].checked_sub(improve_ticks)
    }.ok_or("relative command price overflow")?;
    let crosses = if side == 0 { price >= best[1] } else { price <= best[0] };
    if crosses || price <= 0 {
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
/// quote, the largest absolute inventory the mandate authorizes (each
/// side's size keeps every reachable position inside it, counting the
/// other side's working and in-flight lots), and per side how many ticks
/// behind the best a passive price has a conditional law
/// (the covered queue-removal distances at this cut).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Domain<'a> {
    pub quote_sides: [bool; 2],
    pub maximum_inventory_lots: u64,
    /// Depth actually covered by the cut, with its distance-specific law.
    /// A model reaction has only its own tracked level behind the best.
    pub depth: Option<(&'a super::model::QueueRemovalLaw, [u64; 2])>,
}

impl<'a> Domain<'a> {
    pub(crate) fn depth_at_cut(
        cut: &super::select::ControlInputs<'_>, queue: Option<&'a super::model::QueueRemovalLaw>,
    ) -> Option<(&'a super::model::QueueRemovalLaw, [u64; 2])> {
        let (queue, quote, coverage) = (queue?, cut.economic_bbo?, cut.book.coverage.as_ref()?);
        if cut.book.invalid.is_some() || cut.tick_atoms <= 0 {
            return None;
        }
        let bid_depth = quote.bid.saturating_sub(coverage.bid_floor.max(1)).max(0) / cut.tick_atoms;
        let ask_depth = coverage.ask_ceiling.saturating_sub(quote.ask).max(0) / cut.tick_atoms;
        Some((queue, [bid_depth as u64, ask_depth as u64]))
    }
}

/// Every legal joint relative plan at an observation (direct enumeration,
/// §2 A3), streamed to `visit` without forming the product: per side Keep,
/// Cancel or Amend of the seen order, or Post when none works, at every
/// passive price with a law — inside the spread, at the best, and behind
/// it at covered distances with evidence (and an Amend at the order's own tracked
/// level) — with every size the domain allows. Keep comes first, then
/// each side's one-sided plans, then the two-sided pairs; each plan is
/// charged one unit of `work` before it is visited, so the search ends
/// where the resources do (the error of the charge, with every plan
/// visited before it valid).
pub(crate) fn for_each_candidate(
    observed: &Observable, domain: &Domain<'_>, tick_atoms: i64, work: &mut dyn SolverWork,
    visit: &mut dyn FnMut(&[RelativeCommand], &mut dyn SolverWork) -> Result<()>,
) -> Result<()> {
    let best = best_ticks(observed, tick_atoms)?;
    let spread = best[1] - best[0];
    let inventory = i128::from(observed.inventory);
    let maximum = i128::from(domain.maximum_inventory_lots);
    let side_options = |side: usize| {
        let idle = observed.in_flight[side].is_none() && observed.waiting[side].is_none();
        let amend = observed.orders[side].is_some();
        let cancel = (idle && amend).then_some(RelativeCommand::Cancel { side });
        let room = if side == 0 { maximum - inventory } else { maximum + inventory };
        let room = if idle && domain.quote_sides[side] {
            u64::try_from(room.max(0)).unwrap_or(u64::MAX)
        } else {
            0
        };
        let (depth, max_depth) = match domain.depth {
            Some((queue, limits)) if room > 0 => {
                let limit = usize::try_from(limits[side]).unwrap_or(usize::MAX);
                (&queue.evidence.depth[..queue.evidence.depth.len().min(limit)], Some(queue))
            }
            _ => (&[][..], None),
        };
        let tracked = observed.own_level[side].filter(|_| room > 0).map(|level| {
            if side == 0 { level.price_ticks - best[0] } else { best[1] - level.price_ticks }
        }).filter(|&inside| {
            let distance = inside.unsigned_abs();
            inside < 0 && (distance > depth.len() as u64
                || max_depth.is_none_or(|queue| queue.depth_rates(side, distance).is_err()))
        });
        let deep = depth.iter().enumerate().rev().filter_map(move |(index, evidence)| {
            (evidence.lot_seconds[side] > 0.0 && evidence.level_seconds[side] > 0.0)
                .then_some(-((index + 1) as i64))
        });
        let passive = if room == 0 { 0..0 } else { 0..spread };
        let commands = tracked.into_iter().chain(deep).chain(passive)
            .filter(move |&inside| price(best, side, inside).is_ok())
            .flat_map(move |improve_ticks| {
                (1..=room).map(move |lots| {
                    if amend {
                        RelativeCommand::Amend { side, improve_ticks, lots }
                    } else {
                        RelativeCommand::Post { side, improve_ticks, lots }
                    }
                })
            });
        cancel.into_iter().chain(commands)
    };
    work.charge(1)?;
    visit(&[], work)?;
    for command in side_options(0).chain(side_options(1)) {
        work.charge(1)?;
        visit(std::slice::from_ref(&command), work)?;
    }
    for bid in side_options(0) {
        let bid_price = target_price(best, bid);
        for ask in side_options(1) {
            work.charge(1)?;
            if let (Some(bid_price), Some(ask_price)) = (bid_price, target_price(best, ask))
                && bid_price >= ask_price
            {
                continue;
            }
            visit(&[bid, ask], work)?;
        }
    }
    Ok(())
}

fn target_price(best: [i64; 2], command: RelativeCommand) -> Option<i64> {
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
    use crate::control::kernel::generator::tests::base;

    /// Observations equal but for the policy memory are different decision
    /// states: π may answer them differently.
    #[test]
    fn decision_key_carries_the_ahead_bound() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let mut observed = Observable::of(&state);
        let unbounded = DecisionKey::of(&observed, 1).unwrap();
        assert_eq!(unbounded.ahead_bound, observed.ahead_bound);
        observed.ahead_bound = [Some(3), None];
        let bounded = DecisionKey::of(&observed, 1).unwrap();
        assert_eq!(bounded.ahead_bound, [Some(3), None]);
        assert_ne!(bounded, unbounded);
    }
}
