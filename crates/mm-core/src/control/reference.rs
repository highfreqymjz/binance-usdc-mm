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
/// (`Domain::behind_at_cut`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Domain {
    pub quote_sides: [bool; 2],
    pub maximum_inventory_lots: u64,
    /// Distances 1..=behind_ticks behind the own-side best: each a level
    /// the depth queue law followed with exposure on that side
    /// (`QueueRemovalLaw::depth_rates`) inside the cut's covered book, so a
    /// new order there starts behind its displayed lots (`pipeline::stage`).
    /// 0 where the cut supplies no covered depth: an observation of the
    /// model state carries no displayed level but its own.
    pub behind_ticks: [u64; 2],
}

impl Domain {
    /// The distances behind each best a new passive order has a law at the
    /// cut: the longest run 1..=d of levels the depth queue law followed on
    /// that side, inside the covered book.
    pub(crate) fn behind_at_cut(
        cut: &super::select::ControlInputs<'_>, queue: Option<&super::model::QueueRemovalLaw>,
    ) -> [u64; 2] {
        let (Some(queue), Some(quote), Some(coverage)) = (queue, cut.economic_bbo, cut.book.coverage.as_ref()) else {
            return [0; 2];
        };
        if cut.book.invalid.is_some() || cut.tick_atoms <= 0 {
            return [0; 2];
        }
        std::array::from_fn(|side| {
            let mut distance = 0_u64;
            loop {
                let next = distance + 1;
                let Some(offset) = i64::try_from(next).ok().and_then(|ticks| ticks.checked_mul(cut.tick_atoms)) else { break };
                let covered = if side == 0 {
                    quote.bid.checked_sub(offset).is_some_and(|price| price > 0 && price >= coverage.bid_floor)
                } else {
                    quote.ask.checked_add(offset).is_some_and(|price| price <= coverage.ask_ceiling)
                };
                if !covered || queue.depth_rates(side, next).is_err() {
                    break;
                }
                distance = next;
            }
            distance
        })
    }
}

/// Every legal joint relative plan at an observation (direct enumeration,
/// §2 A3), streamed to `visit` without forming the product: per side Keep,
/// Cancel or Amend of the seen order, or Post when none works, at every
/// passive price with a law — inside the spread, at the best, and behind
/// it to `domain.behind_ticks` (and an Amend at the order's own tracked
/// level) — with every size the domain allows. Keep comes first, then
/// each side's one-sided plans, then the two-sided pairs; each plan is
/// charged one unit of `work` before it is visited, so the search ends
/// where the resources do (the error of the charge, with every plan
/// visited before it valid).
pub(crate) fn for_each_candidate(
    observed: &Observable, domain: &Domain, tick_atoms: i64, work: &mut dyn SolverWork,
    visit: &mut dyn FnMut(&[RelativeCommand], &mut dyn SolverWork) -> Result<()>,
) -> Result<()> {
    let best = best_ticks(observed, tick_atoms)?;
    let spread = best[1] - best[0];
    let inventory = i128::from(observed.inventory);
    let maximum = i128::from(domain.maximum_inventory_lots);
    let side_options = |side: usize| -> Result<Vec<RelativeCommand>> {
        let mut options = Vec::new();
        if observed.in_flight[side].is_some() || observed.waiting[side].is_some() {
            return Ok(options);
        }
        // Lots this side may hold working: buying raises the position.
        let room = if side == 0 { maximum - inventory } else { maximum + inventory };
        let room = u64::try_from(room.max(0)).unwrap_or(0);
        let behind = i64::try_from(domain.behind_ticks[side]).map_err(|_| "depth domain overflow")?;
        let mut improves: Vec<i64> = (-behind..spread).collect();
        // The order's own tracked level behind the best keeps its law.
        if let Some(level) = observed.own_level[side] {
            let inside = if side == 0 { level.price_ticks - best[0] } else { best[1] - level.price_ticks };
            if inside < -behind {
                improves.insert(0, inside);
            }
        }
        match observed.orders[side] {
            Some(_) => {
                options.push(RelativeCommand::Cancel { side });
                if domain.quote_sides[side] {
                    for &improve_ticks in &improves {
                        if price(best, side, improve_ticks).is_err() {
                            continue;
                        }
                        for lots in 1..=room {
                            options.push(RelativeCommand::Amend { side, improve_ticks, lots });
                        }
                    }
                }
            }
            None if domain.quote_sides[side] => {
                for &improve_ticks in &improves {
                    if price(best, side, improve_ticks).is_err() {
                        continue;
                    }
                    for lots in 1..=room {
                        options.push(RelativeCommand::Post { side, improve_ticks, lots });
                    }
                }
            }
            None => {}
        }
        Ok(options)
    };
    let (bids, asks) = (side_options(0)?, side_options(1)?);
    work.charge(1)?;
    visit(&[], work)?;
    for command in bids.iter().chain(&asks) {
        work.charge(1)?;
        visit(std::slice::from_ref(command), work)?;
    }
    for bid in &bids {
        let bid_price = target_price(best, *bid);
        for ask in &asks {
            // Two orders on one price level would cross the passive domain.
            if let (Some(bid_price), Some(ask_price)) = (bid_price, target_price(best, *ask))
                && bid_price >= ask_price
            {
                continue;
            }
            work.charge(1)?;
            visit(&[*bid, *ask], work)?;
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
