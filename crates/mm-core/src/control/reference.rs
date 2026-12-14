//! The frozen reactive reference policy π of the value release (final
//! design §5.3). π reads only what the Trader observes
//! (`Observable`: no latent queue position, command phase or unreported
//! fill) and answers with command intents in relative terms: per side,
//! Keep, Cancel, Amend or Post at the own-side best or a number of ticks
//! inside the spread, with a size. Observation-equivalent states share one
//! decision by construction. An observation without an entry keeps (the
//! legal Wait/Keep baseline, §5.3: the first feasible reference, not the
//! first operating seed).
//!
//! At a real cut, deeper quotes use observed depth inside the covered
//! book at distances supported by the conditional queue law; a model
//! reaction quotes every distance the law supports and its order joins
//! that distance's level law (`Domain::depth_in_model`).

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
pub(crate) fn best_ticks(observed: &Observable, tick_atoms: i64) -> Result<[i64; 2]> {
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
                // An amendment requests a working order: zero lots is no
                // order (a Cancel removes one), exactly as for a Post.
                if lots == 0 {
                    return Err("a reference Amend to zero lots".into());
                }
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

/// The side whose fills reduce the inventory the Trader sees (bid for a
/// short, ask for a long), and the inventory's size in lots; None when flat.
pub(crate) fn absorbing_side(observed: &Observable) -> Option<(usize, u64)> {
    match observed.inventory {
        0 => None,
        q if q < 0 => Some((0, q.unsigned_abs())),
        q => Some((1, q.unsigned_abs())),
    }
}

/// An ordinary reference reaction retires or reprices an existing
/// generation and never opens new directional exposure (finite
/// commitment, final plan §3.2). The one exception is the inventory
/// absorption budget (§4.2): on the side that reduces the seen inventory,
/// the reaction may Post or Amend up to |q| lots in all, so its fills only
/// retire inventory, never reverse it, and every cycle of fills is bounded
/// by the inventory and the other side's finite commitment. The live
/// candidate domain is independent of this restriction.
fn committed_reaction(observed: &Observable, plan: &[RelativeCommand]) -> bool {
    let mut used = [false; 2];
    let absorbing = absorbing_side(observed);
    plan.iter().all(|&command| {
        let side = command.side();
        if side >= 2 || std::mem::replace(&mut used[side], true)
            || observed.in_flight[side].is_some() || observed.waiting[side].is_some()
        {
            return false;
        }
        let budget = absorbing.filter(|&(reducing, _)| reducing == side).map_or(0, |(_, lots)| lots);
        match (command, observed.orders[side]) {
            (RelativeCommand::Post { lots, .. }, None) => lots > 0 && lots <= budget,
            (RelativeCommand::Post { .. }, Some(_)) => false,
            (RelativeCommand::Cancel { .. }, order) => order.is_some(),
            (RelativeCommand::Amend { .. }, None) => false,
            (RelativeCommand::Amend { lots, .. }, Some(order)) => {
                let seen = observed.own_remaining[side].unwrap_or(order.remaining).min(order.remaining);
                lots > 0 && (lots <= seen || lots <= budget)
            }
        }
    })
}

/// The venue domain an absorbing Maker Post must satisfy (final plan
/// §3.2): the LIMIT filters (lot, quantity range, price range, minimum
/// notional — a Maker Post is not reduce-only) and the `PERCENT_PRICE`
/// band around the Official Mark the Trader sees.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct AbsorptionLegality {
    pub limits: crate::rules::LimitRules,
    pub lot_atoms: i64,
    pub band: Option<crate::rules::PriceBand>,
}

impl AbsorptionLegality {
    pub(crate) fn of(contract: &crate::contracts::Contract) -> Self {
        Self { limits: contract.limits.clone(), lot_atoms: contract.units().lot, band: contract.price_band.clone() }
    }

    /// The largest legal lots ≤ `wanted` at `price_ticks` on `side`, or
    /// None where no positive legal quantity exists there.
    fn lots(&self, observed: &Observable, side: usize, price_ticks: i64, tick_atoms: i64, wanted: u64) -> Result<Option<u64>> {
        let price = price_ticks.checked_mul(tick_atoms).ok_or("absorption price overflow")?;
        if let Some(band) = &self.band {
            band.validate()?;
            let Some(mark) = observed.official_mark_exact_atoms.filter(|&mark| mark > 0) else {
                return Ok(None);
            };
            // A forecast Mark is rounded up to a half atom: the true Mark
            // lies in [mark − scale/2, mark]. Bound conservatively.
            let scale = 10_i128.pow(crate::facts::MARK_EXACT_SCALE.into());
            let low = if observed.rounded_mark { mark - scale / 2 } else { mark };
            if low <= 0 { return Ok(None); }
            let denominator = scale.checked_mul(10_i128.pow(u32::from(band.multiplier_decimals)))
                .ok_or("price band scale overflow")?;
            let legal = if side == 0 {
                let ceiling = low.checked_mul(i128::from(band.multiplier_up)).ok_or("price band overflow")? / denominator;
                i128::from(price) <= ceiling
            } else {
                let product = mark.checked_mul(i128::from(band.multiplier_down)).ok_or("price band overflow")?;
                let floor = product / denominator + i128::from(product % denominator != 0);
                i128::from(price) >= floor
            };
            if !legal { return Ok(None); }
        }
        let lot = self.lot_atoms;
        if lot <= 0 { return Err("invalid lot size".into()); }
        let maximum = u64::try_from(self.limits.max_quantity / lot).unwrap_or(0);
        let mut lots = wanted.min(maximum);
        while lots > 0 {
            let quantity = i64::try_from(lots).ok().and_then(|lots| lots.checked_mul(lot))
                .ok_or("absorption quantity overflow")?;
            if self.limits.check(price, quantity, false).is_ok() {
                return Ok(Some(lots));
            }
            // Below the minimum quantity or notional no smaller lots pass.
            if quantity < self.limits.min_quantity
                || i128::from(price) * i128::from(quantity) < self.limits.min_notional_product_atoms
            {
                return Ok(None);
            }
            lots -= 1;
        }
        Ok(None)
    }
}

/// The declared inventory-absorbing reaction (final plan §4.2): where π has
/// no decision for an observation holding inventory whose reducing side
/// has no order and no command outstanding, a passive Maker Post at the
/// own-side best. Its size is the safe reduction over the Trader's
/// inventory belief: with no order and no command on the reducing side,
/// no hidden fill there can reduce the true inventory below what is seen
/// (unreported fills of the other side only enlarge |q|), so the infimum of
/// |q| over the belief is the seen |q|; it is then cut to the venue's
/// legal domain. It only reduces inventory, opens no new directional risk
/// and is no forced close: the cancel-and-reduce bridge remains the
/// release's continuation (`ReleaseInputs::bridge_ns`). It is a declared
/// executable reference, not the optimal inventory continuation.
pub(crate) fn absorbing_reaction(observed: &Observable, tick_atoms: i64, legality: &AbsorptionLegality) -> Result<Option<Vec<RelativeCommand>>> {
    let Some((side, lots)) = absorbing_side(observed) else { return Ok(None) };
    if observed.orders[side].is_some() || observed.in_flight[side].is_some()
        || observed.waiting[side].is_some() || observed.reducing
    {
        return Ok(None);
    }
    let best = best_ticks(observed, tick_atoms)?;
    let Some(lots) = legality.lots(observed, side, price(best, side, 0)?, tick_atoms, lots)? else {
        return Ok(None);
    };
    Ok(Some(vec![RelativeCommand::Post { side, improve_ticks: 0, lots }]))
}

/// π: decisions by observation; Keep where none.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct ReferencePolicy {
    pub tick_atoms: i64,
    pub decisions: BTreeMap<DecisionKey, Vec<RelativeCommand>>,
    /// The venue domain of the declared absorbing reaction; None declares
    /// no absorbing reaction (Keep where π has no decision).
    pub absorption: Option<AbsorptionLegality>,
}

impl ReactivePolicy for ReferencePolicy {
    fn finite_commitment(&self) -> bool { true }

    fn wealth_is_final(&self, state: &super::kernel::joint_fill::State) -> bool {
        super::terminal::wealth_is_final(state) && state.unreported.iter().all(Option::is_none)
    }

    fn continuation_state(&self, state: super::kernel::generator::ModelState) -> super::kernel::generator::ModelState {
        // The fill reward was booked on entry. Until reports settle the
        // observable policy can still react to a different inventory.
        if self.wealth_is_final(&state.core) { super::terminal::disposal_continuation(state) }
        else { state }
    }

    fn react(&self, observed: &Observable) -> Result<Vec<Change>> {
        if observed.economic_bbo_atoms.is_none() {
            return Ok(Vec::new());
        }
        match self.decisions.get(&DecisionKey::of(observed, self.tick_atoms)?) {
            Some(plan) if !committed_reaction(observed, plan) =>
                Err("Unknown: reference reaction exceeds current order commitments".into()),
            Some(plan) => materialize(observed, plan, self.tick_atoms),
            None => match self.absorption.as_ref()
                .map(|legality| absorbing_reaction(observed, self.tick_atoms, legality)).transpose()?.flatten()
            {
                Some(plan) => materialize(observed, &plan, self.tick_atoms),
                None => Ok(Vec::new()),
            },
        }
    }
}

/// The legal domain of a decision in relative terms: which sides may
/// quote, the largest absolute inventory the mandate authorizes (each
/// side's size keeps every reachable position inside it, counting the
/// other side's working and in-flight lots), and per side how many ticks
/// behind the best a passive price has a conditional law
/// (the covered queue-removal distances at this cut).
#[derive(Clone, Copy)]
pub(crate) struct Domain<'a> {
    pub quote_sides: [bool; 2],
    pub maximum_inventory_lots: u64,
    /// Depth actually covered by the cut, with its distance-specific law
    /// (`depth_at_cut`); for a model reaction, every distance the law
    /// supports (`depth_in_model`). The source says which.
    pub depth: Option<(&'a super::model::QueueRemovalLaw, [u64; 2], DepthSource)>,

}

impl std::fmt::Debug for Domain<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Domain")
            .field("quote_sides", &self.quote_sides)
            .field("maximum_inventory_lots", &self.maximum_inventory_lots)
            .field("depth", &self.depth)
            .finish_non_exhaustive()
    }
}

/// Where a domain's deep levels come from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DepthSource {
    /// A real cut: the level an order joins is the covered book's
    /// (`pipeline::track_own_levels`); a distance needs the depth law
    /// that evolves it.
    Cut,
    /// A model state: the level an unfollowed order joins is the invariant
    /// law of its distance (`market_events::untracked_level`); a distance
    /// needs that law too (`QueueRemovalLaw::invariant_level_mean`). At a
    /// distance whose lots join and never leave (κ = 0, α > 0) the live
    /// decision may still quote on the covered book while a model reaction
    /// never does: a deliberate, conservative difference (no level law is
    /// made up for the reaction; the live level is the book's).
    #[cfg(test)]
    Model,
}

impl<'a> Domain<'a> {
    pub(crate) fn depth_at_cut(
        cut: &super::select::ControlInputs<'_>, queue: Option<&'a super::model::QueueRemovalLaw>,
    ) -> Option<(&'a super::model::QueueRemovalLaw, [u64; 2], DepthSource)> {
        let (queue, quote, coverage) = (queue?, cut.economic_bbo?, cut.book.coverage.as_ref()?);
        if cut.book.invalid.is_some() || cut.tick_atoms <= 0 {
            return None;
        }
        let bid_depth = quote.bid.saturating_sub(coverage.bid_floor.max(1)).max(0) / cut.tick_atoms;
        let ask_depth = coverage.ask_ceiling.saturating_sub(quote.ask).max(0) / cut.tick_atoms;
        Some((queue, [bid_depth as u64, ask_depth as u64], DepthSource::Cut))
    }

    /// The depth of a model reaction (the release's reference): a
    /// model state carries no book behind the best but its own followed
    /// level, so every distance whose level the depth queue law gives an
    /// invariant law on a side is in its domain (`QueueRemovalLaw::
    /// invariant_level_mean`, the criterion of `market_events::
    /// untracked_level` itself: exposure, and lots that leave where lots
    /// join); the level a reaction's order joins there is that law at its
    /// effect, never a level the state does not hold. None without the law.
    #[cfg(test)]
    pub(crate) fn depth_in_model(
        queue: Option<&'a super::model::QueueRemovalLaw>,
    ) -> Option<(&'a super::model::QueueRemovalLaw, [u64; 2], DepthSource)> {
        let queue = queue?;
        let followed = u64::try_from(queue.evidence.depth.len()).unwrap_or(u64::MAX);
        Some((queue, [followed; 2], DepthSource::Model))
    }
}

/// The legal sizes of a command at a price (§6.1 legal domain): the least
/// and the greatest lots the venue (tick, lot, minimum quantity and
/// notional) and the mandate (Post capacity) admit for `side` at
/// `price_ticks`; `amend` for a replacement of the side's working order,
/// whose lots are its remaining quantity. The enumeration intersects it
/// with the inventory room of the domain.
pub(crate) trait SizeRule {
    fn sizes(&self, side: usize, price_ticks: i64, amend: bool) -> Result<(u64, u64)>;
}

/// The lot grid alone: every whole lot. A test rule; production
/// reactions use the venue's (`release::VenueSizes`).
#[cfg(test)]
pub(crate) struct LotGrid;

#[cfg(test)]
impl SizeRule for LotGrid {
    fn sizes(&self, _: usize, _: i64, _: bool) -> Result<(u64, u64)> {
        Ok((1, u64::MAX))
    }
}

/// One passive price of a side with its legal sizes (`minimum > maximum`:
/// a price with no legal quantity, kept for the coverage record).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Level {
    pub improve_ticks: i64,
    pub price_ticks: i64,
    pub minimum: u64,
    pub maximum: u64,
}

impl Level {
    pub(crate) fn sizes(&self) -> u64 {
        if self.minimum > self.maximum { 0 } else { self.maximum - self.minimum + 1 }
    }
}

/// One side's legal domain at an observation: Cancel of the seen order,
/// and per passive price with a law its legal sizes, as Amend of the seen
/// order or Post when none works.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct SideDomain {
    pub cancel: bool,
    pub amend: bool,
    /// The own tracked level, the covered deep levels from the deepest,
    /// then the best and the prices inside the spread (the search visits
    /// them in `SideDomain::priority`).
    pub levels: Vec<Level>,
    /// Outside the covered domain (§6.1 "覆盖外候选明确记录"): legal
    /// prices behind the best inside the covered book whose depth has no
    /// queue evidence on this side, and the deepest distance behind the
    /// best that has it (deeper legal prices are uncovered too).
    pub lawless_prices: u32,
    pub covered_depth_ticks: u64,
    /// Sizes the venue and mandate admit above the inventory room, summed
    /// over the prices (saturating).
    pub sizes_beyond_room: u64,
}

impl SideDomain {
    /// Only the independently tracked own level can precede the sorted
    /// run. The rest were generated in increasing improvement order.
    pub(crate) fn level_index(&self, improve: i64) -> Option<usize> {
        let (first, ordered) = self.levels.split_first()?;
        if first.improve_ticks == improve {
            Some(0)
        } else {
            ordered.binary_search_by_key(&improve, |level| level.improve_ticks).ok().map(|index| index + 1)
        }
    }

    fn command(&self, side: usize, level: &Level, lots: u64) -> RelativeCommand {
        if self.amend {
            RelativeCommand::Amend { side, improve_ticks: level.improve_ticks, lots }
        } else {
            RelativeCommand::Post { side, improve_ticks: level.improve_ticks, lots }
        }
    }

    /// The side's one-sided commands in search priority (final design,
    /// final design "联合报价搜索" "盘口单侧及双侧代表性合法价量尽早交错访问，再价差改善/其他深档及剩余区域"):
    /// the Cancel of the seen order; then each priced level's
    /// representatives, the two ends of its legal size interval (the least
    /// and the greatest legal quantity: the venue/mandate and inventory
    /// bounds), levels by their distance from the best — the best first,
    /// then a tick inside before a tick behind at each distance; then the
    /// sizes strictly between the ends, levels in the same order. A
    /// permutation of the side's commands: the order changes, never the
    /// domain. Its runs are admitted against `work`.
    fn priority(&self, work: &mut dyn SolverWork) -> Result<SideOrder> {
        let mut levels: Vec<usize> = Vec::new();
        super::inventory::reserve_solver_items::<usize>(work, self.levels.len())?;
        levels.try_reserve_exact(self.levels.len())
            .map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: search order"))?;
        levels.extend((0..self.levels.len()).filter(|&index| self.levels[index].sizes() > 0));
        levels.sort_by_key(|&index| {
            let improve = self.levels[index].improve_ticks;
            (improve.unsigned_abs(), improve < 0)
        });
        let capacity = usize::from(self.cancel) + 3 * levels.len();
        super::inventory::reserve_solver_items::<(Run, u128)>(work, capacity)?;
        let mut order = SideOrder { runs: Vec::new(), ends: Vec::new() };
        order.runs.try_reserve_exact(capacity)
            .and_then(|()| order.ends.try_reserve_exact(capacity))
            .map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: search order"))?;
        if self.cancel {
            order.push(Run { level: None, first: 0, last: 0 });
        }
        for &index in &levels {
            let level = &self.levels[index];
            order.push(Run { level: Some(index), first: level.minimum, last: level.minimum });
            if level.maximum > level.minimum {
                order.push(Run { level: Some(index), first: level.maximum, last: level.maximum });
            }
        }
        for &index in &levels {
            let level = &self.levels[index];
            if level.maximum - level.minimum >= 2 {
                order.push(Run { level: Some(index), first: level.minimum + 1, last: level.maximum - 1 });
            }
        }
        Ok(order)
    }

    /// The `index`-th one-sided command of `order` (`priority`) with its
    /// price (None: the Cancel).
    fn option(&self, side: usize, order: &SideOrder, index: u128) -> (RelativeCommand, Option<i64>) {
        let run = order.ends.partition_point(|&end| end <= index);
        let before = if run == 0 { 0 } else { order.ends[run - 1] };
        let Run { level, first, .. } = order.runs[run];
        match level {
            None => (RelativeCommand::Cancel { side }, None),
            Some(level) => {
                let level = &self.levels[level];
                // `index − before` is below the run's length, a u64.
                let lots = first + (index - before) as u64;
                (self.command(side, level, lots), Some(level.price_ticks))
            }
        }
    }

    /// The number of one-sided commands.
    pub(crate) fn count(&self) -> u128 {
        self.levels.iter().fold(u128::from(self.cancel), |count, level| {
            count.saturating_add(u128::from(level.sizes()))
        })
    }
}

/// A run of one side's one-sided commands in search priority: the Cancel
/// (`level` None), or the sizes `first..=last` of one level (an index of
/// `SideDomain::levels`).
#[derive(Clone, Copy, Debug)]
struct Run {
    level: Option<usize>,
    first: u64,
    last: u64,
}

/// One side's commands in search priority (`SideDomain::priority`): its
/// runs and, per run, the number of commands through it.
struct SideOrder {
    runs: Vec<Run>,
    ends: Vec<u128>,
}

impl SideOrder {
    fn push(&mut self, run: Run) {
        let end = self.count() + u128::from(run.last - run.first) + 1;
        self.runs.push(run);
        self.ends.push(end);
    }

    fn count(&self) -> u128 {
        self.ends.last().copied().unwrap_or(0)
    }

    fn run_end(&self, index: u128) -> u128 {
        self.ends[self.ends.partition_point(|&end| end <= index)]
    }
}

/// The legal joint domain at an observation (direct enumeration, §6.1):
/// both sides' domains; the joint plans are Keep, every one-sided command
/// and every pair whose two prices do not cross.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct CandidateDomain {
    pub sides: [SideDomain; 2],
}

impl CandidateDomain {
    pub(crate) fn of(
        observed: &Observable, domain: &Domain<'_>, tick_atoms: i64, sizes: &dyn SizeRule, work: &mut dyn SolverWork,
    ) -> Result<Self> {
        let best = best_ticks(observed, tick_atoms)?;
        let spread = best[1] - best[0];
        let inventory = i128::from(observed.inventory);
        let maximum = i128::from(domain.maximum_inventory_lots);
        let mut sides: [SideDomain; 2] = Default::default();
        for (side, out) in sides.iter_mut().enumerate() {
            let idle = observed.in_flight[side].is_none() && observed.waiting[side].is_none();
            let amend = observed.orders[side].is_some();
            out.cancel = idle && amend;
            out.amend = amend;
            let room = if side == 0 { maximum - inventory } else { maximum + inventory };
            let room = if idle && domain.quote_sides[side] { u64::try_from(room.max(0)).unwrap_or(u64::MAX) } else { 0 };
            if room == 0 {
                continue;
            }
            let (depth, queue, source) = match domain.depth {
                Some((queue, limits, source)) => {
                    let limit = usize::try_from(limits[side]).unwrap_or(usize::MAX);
                    (&queue.evidence.depth[..queue.evidence.depth.len().min(limit)], Some(queue), source)
                }
                None => (&[][..], None, DepthSource::Cut),
            };
            // Entry d − 1 is d ticks behind the best: its depth law (a cut)
            // or also its level's invariant law (a model state).
            let lawful = |index: usize| {
                let evidence = &depth[index];
                evidence.lot_seconds[side] > 0.0 && evidence.level_seconds[side] > 0.0
                    && (source == DepthSource::Cut
                        || queue.is_some_and(|queue| queue.invariant_level_mean(side, index as u64 + 1).is_ok()))
            };
            // The own order's tracked level behind the best when the depth
            // domain does not hold its distance.
            let tracked = observed.own_level[side].map(|level| {
                if side == 0 { level.price_ticks - best[0] } else { best[1] - level.price_ticks }
            }).filter(|&inside| {
                let distance = inside.unsigned_abs();
                inside < 0 && usize::try_from(distance - 1).ok().is_none_or(|index| index >= depth.len() || !lawful(index))
            });
            let lawless = (0..depth.len()).filter(|&index| !lawful(index)).count();
            out.lawless_prices = u32::try_from(lawless).unwrap_or(u32::MAX);
            out.covered_depth_ticks = (0..depth.len()).rposition(lawful).map_or(0, |index| index as u64 + 1);
            let deep = (0..depth.len()).rev().filter_map(|index| lawful(index).then_some(-((index + 1) as i64)));
            // The price interval may span many ticks. Admit the real
            // levels before enumerating it, with no duplicate price vector.
            let count = usize::try_from(spread).ok()
                .and_then(|n| n.checked_add(depth.len() - lawless))
                .and_then(|n| n.checked_add(usize::from(tracked.is_some())))
                .ok_or("candidate price count overflow")?;
            super::inventory::reserve_solver_items::<Level>(work, count)?;
            out.levels.try_reserve_exact(count).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: candidate levels"))?;
            for improve_ticks in tracked.into_iter().chain(deep).chain(0..spread) {
                let Ok(price_ticks) = price(best, side, improve_ticks) else { continue };
                let (least, most) = sizes.sizes(side, price_ticks, amend)?;
                let minimum = least.max(1);
                if most > room {
                    out.sizes_beyond_room = out.sizes_beyond_room.saturating_add(most - room.max(minimum - 1));
                }
                out.levels.push(Level { improve_ticks, price_ticks, minimum, maximum: most.min(room) });
            }
        }
        Ok(Self { sides })
    }

    /// Whether a relative plan is in the domain: each command's side
    /// admits it at its price and size.
    pub(crate) fn admits(&self, plan: &[RelativeCommand]) -> bool {
        plan.iter().all(|&command| {
            let side = &self.sides[command.side()];
            let (amend, improve, lots) = match command {
                RelativeCommand::Cancel { .. } => return side.cancel,
                RelativeCommand::Post { improve_ticks, lots, .. } => (false, improve_ticks, lots),
                RelativeCommand::Amend { improve_ticks, lots, .. } => (true, improve_ticks, lots),
            };
            side.amend == amend && side.level_index(improve).is_some_and(|index| {
                let level = &side.levels[index];
                (level.minimum..=level.maximum).contains(&lots)
            })
        })
    }

    /// The number of joint plans: Keep, the one-sided commands and the
    /// pairs whose prices do not cross.
    pub(crate) fn count(&self) -> u128 {
        let [bid, ask] = &self.sides;
        let mut pairs = u128::from(bid.cancel).saturating_mul(ask.count())
            .saturating_add(u128::from(ask.cancel).saturating_mul(bid.count()))
            .saturating_sub(u128::from(bid.cancel && ask.cancel));
        // Only the optional leading tracked level can be out of
        // price order. Count it separately on each side. The rest are
        // increasing bids and decreasing asks: once an ask crosses a
        // bid it also crosses all higher bids. Sweep each level once.
        if let (Some((first_bid, bids)), Some((first_ask, asks))) =
            (bid.levels.split_first(), ask.levels.split_first())
        {
            let above = ask.levels.iter().filter(|a| first_bid.price_ticks < a.price_ticks)
                .map(|a| u128::from(a.sizes())).sum::<u128>();
            pairs = pairs.saturating_add(u128::from(first_bid.sizes()).saturating_mul(above));
            let mut end = asks.len();
            let mut available = asks.iter().map(|a| u128::from(a.sizes())).sum::<u128>();
            for b in bids {
                while end > 0 && asks[end - 1].price_ticks <= b.price_ticks {
                    end -= 1;
                    available -= u128::from(asks[end].sizes());
                }
                let tracked = if first_ask.price_ticks > b.price_ticks { u128::from(first_ask.sizes()) } else { 0 };
                pairs = pairs.saturating_add(u128::from(b.sizes()).saturating_mul(available + tracked));
            }
        }
        1_u128.saturating_add(bid.count()).saturating_add(ask.count()).saturating_add(pairs)
    }

    /// Every joint plan streamed to `visit` without forming the product,
    /// in the search priority of `for_each_from` with no prior plan.
    #[cfg(test)]
    pub(crate) fn for_each(
        &self, work: &mut dyn SolverWork,
        visit: &mut dyn FnMut(&[RelativeCommand], &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        self.for_each_from(&[], work, visit)
    }

    /// Whether a plan is a priced pair whose bid is not below its ask.
    fn crosses(&self, plan: &[RelativeCommand]) -> bool {
        let level = |command: RelativeCommand| match command {
            RelativeCommand::Post { side, improve_ticks, .. } | RelativeCommand::Amend { side, improve_ticks, .. } => {
                let domain = &self.sides[side];
                domain.level_index(improve_ticks).map(|index| domain.levels[index].price_ticks)
            }
            RelativeCommand::Cancel { .. } => None,
        };
        match plan {
            [bid, ask] => matches!((level(*bid), level(*ask)), (Some(bid), Some(ask)) if bid >= ask),
            _ => false,
        }
    }

    /// Every joint plan of the domain streamed to `visit` once, without
    /// forming the product, in the search priority of the final design
    /// (final design "联合报价搜索" "基准 Keep/Wait，仍相容上一赢家与参考计划优先，盘口单侧及双侧代表性合法价量尽早交错访问，再价差改善/其他深档及剩余区域…避免先遍历全单侧数量才开始双侧"):
    ///
    /// 1. the baseline (Keep/Wait);
    /// 2. each plan of `prior` in its order (the decision passes the
    ///    previous winner, then the reference policy's plan at this
    ///    observation) that the domain holds — at most one command per
    ///    side, bid first, legal prices and sizes, not crossing — and that
    ///    was not visited already;
    /// 3. everything else in shells over the two sides' priority orders
    ///    (`SideDomain::priority`: Cancel, the representatives at the best,
    ///    then those of the spread improvements and deeper levels, then the
    ///    sizes between them): shell k holds the bid's k-th and the ask's
    ///    k-th one-sided plans and every pair whose later leg is the k-th
    ///    of its side. One-sided and two-sided plans therefore interleave
    ///    from the first shell (the best's least sizes on each side, then
    ///    their pair), and a search the resources end has reached the same
    ///    leading part of both sides alone and paired.
    ///
    /// The order is a proposal priority only: the domain, and the plan
    /// counts of `count`, are unchanged. Each plan and each excluded run
    /// of crossing pairs is charged one unit of `work`, so
    /// the search ends where the resources do (the error of the charge,
    /// with every plan visited before it valid).
    #[cfg(test)]
    pub(crate) fn for_each_from(
        &self, prior: &[&[RelativeCommand]], work: &mut dyn SolverWork,
        visit: &mut dyn FnMut(&[RelativeCommand], &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        self.for_each_from_until(prior, &mut [0; 4], work, &|| false, &|_| false, &|_| {}, visit)
    }

    pub(crate) fn for_each_from_until(
        &self, prior: &[&[RelativeCommand]], cursor: &mut [u64; 4], work: &mut dyn SolverWork,
        dominated: &dyn Fn() -> bool,
        fixed_leg_dominated: &dyn Fn(RelativeCommand) -> bool,
        bounded: &dyn Fn(u128),
        visit: &mut dyn FnMut(&[RelativeCommand], &mut dyn SolverWork) -> Result<()>,
    ) -> Result<()> {
        work.charge(1)?;
        visit(&[], work)?;
        let mut first: [&[RelativeCommand]; 2] = [&[]; 2];
        let mut firsts = 0;
        for &plan in prior.iter() {
            if dominated() { return Ok(()); }
            let holds = !plan.is_empty() && plan.len() <= 2 && self.admits(plan) && !self.crosses(plan)
                && plan.windows(2).all(|pair| pair[0].side() < pair[1].side());
            if !holds || first[..firsts].contains(&plan) || firsts == first.len() {
                continue;
            }
            work.charge(1)?;
            visit(plan, work)?;
            first[firsts] = plan;
            firsts += 1;
        }
        if dominated() { return Ok(()); }
        let first = &first[..firsts];
        let mut step = |plan: &[RelativeCommand], work: &mut dyn SolverWork| -> Result<()> {
            if first.contains(&plan) {
                return Ok(());
            }
            work.charge(1)?;
            visit(plan, work)
        };
        let orders = [self.sides[0].priority(work)?, self.sides[1].priority(work)?];
        let counts = [orders[0].count(), orders[1].count()];
        let option = |side: usize, index: u128| self.sides[side].option(side, &orders[side], index);
        // The cursor is a proposal order only. Rebuild priorities and
        // legality at this cut, visit the suffix, then wrap exactly once.
        // Keep and compatible incumbent proposals above always run first.
        let shells = counts[0].max(counts[1]);
        let [mut start, singles, asks, bids] = cursor.map(u128::from);
        if start >= shells { start = 0; *cursor = [0; 4]; }
        let saved = if *cursor == [0; 4] { [0; 3] } else { [singles, asks, bids] };
        let save = |shell: u128, side: u128, ask: u128, bid: u128| {
            [shell, side, ask, bid].map(|n| u64::try_from(n).unwrap_or(u64::MAX))
        };
        let suffix = (start..shells).map(|k| (k, false));
        let wrap = (0..(start + u128::from(saved != [0; 3]))).map(|k| (k, true));
        for (shell, wrapping) in suffix.chain(wrap) {
            let split = shell == start;
            let [begin, ask_begin, bid_begin] = if split && !wrapping { saved } else { [0; 3] };
            let [end, ask_end, bid_end] = if split && wrapping { saved } else { [2, u128::MAX, u128::MAX] };
            for side in begin.min(2)..end.min(2) {
                let side = side as usize;
                if shell < counts[side] {
                    *cursor = save(shell, side as u128, 0, 0);
                    step(&[option(side, shell).0], work)?;
                    *cursor = save(shell, side as u128 + 1, 0, 0);
                    if dominated() { return Ok(()); }
                }
            }
            // Each led run has its own offset since crossing runs can skip
            // different numbers of partners on the two sides.
            let bid_led = if shell < counts[0] { (shell + 1).min(counts[1]).min(ask_end) } else { 0 };
            let ask_led = if shell < counts[1] { shell.min(counts[0]).min(bid_end) } else { 0 };
            let bid = (bid_led > 0).then(|| option(0, shell));
            let ask = (ask_led > 0).then(|| option(1, shell));
            let mut next_ask = ask_begin.min(bid_led);
            let mut next_bid = bid_begin.min(ask_led);
            while next_ask < bid_led || next_bid < ask_led {
                *cursor = save(shell, 2, next_ask, next_bid);
                let other = if next_ask >= bid_led { next_bid }
                    else if next_bid >= ask_led { next_ask }
                    else { next_ask.min(next_bid) };
                if next_ask < bid_led && next_ask == other {
                    let (bid, bid_price) = bid.expect("bid-led shell has a bid");
                    let (ask, ask_price) = option(1, other);
                    if matches!((bid_price, ask_price), (Some(bid), Some(ask)) if bid >= ask) {
                        work.charge(1)?;
                        next_ask = orders[1].run_end(other).min(bid_led);
                    } else if fixed_leg_dominated(bid) {
                        let end = orders[1].run_end(other).min(bid_led);
                        bounded((end - other) as u128);
                        work.charge(1)?;
                        next_ask = end;
                    } else {
                        step(&[bid, ask], work)?;
                        next_ask += 1;
                        *cursor = save(shell, 2, next_ask, next_bid);
                        if dominated() { return Ok(()); }
                    }
                }
                if next_bid < ask_led && next_bid == other {
                    *cursor = save(shell, 2, next_ask, next_bid);
                    let (ask, ask_price) = ask.expect("ask-led shell has an ask");
                    let (bid, bid_price) = option(0, other);
                    if matches!((bid_price, ask_price), (Some(bid), Some(ask)) if bid >= ask) {
                        work.charge(1)?;
                        next_bid = orders[0].run_end(other).min(ask_led);
                    } else if fixed_leg_dominated(ask) {
                        let end = orders[0].run_end(other).min(ask_led);
                        bounded((end - other) as u128);
                        work.charge(1)?;
                        next_bid = end;
                    } else {
                        step(&[bid, ask], work)?;
                        next_bid += 1;
                        *cursor = save(shell, 2, next_ask, next_bid);
                        if dominated() { return Ok(()); }
                    }
                }
            }
        }
        *cursor = [0; 4];
        Ok(())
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

    /// the publication reference reactions at depth: on a model state (no book behind
    /// the best), the domain holds every distance the depth law has
    /// exposure at — 1 tick behind, not 2 (never followed) — as Post and
    /// pair plans; without the law it holds no deep price.
    #[test]
    fn a_model_reaction_quotes_the_depth_its_law_supports() {
        let queue = crate::control::kernel::market_events::tests::poisson_two_at_one_tick();
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let observed = Observable::of(&state);
        let work = &mut usize::MAX.clone();
        let deep = |domain: &CandidateDomain, side: usize| -> Vec<i64> {
            domain.sides[side].levels.iter().map(|level| level.improve_ticks).filter(|&inside| inside < 0).collect()
        };
        let domain = Domain {
            quote_sides: [true, true], maximum_inventory_lots: 1, depth: Domain::depth_in_model(Some(&queue)),
        };
        let candidates = CandidateDomain::of(&observed, &domain, 1, &LotGrid, work).unwrap();
        assert_eq!(deep(&candidates, 0), vec![-1]);
        assert_eq!(deep(&candidates, 1), vec![-1]);
        assert_eq!(candidates.sides[0].lawless_prices, 1);
        assert!(candidates.admits(&[RelativeCommand::Post { side: 0, improve_ticks: -1, lots: 1 }]));
        assert!(candidates.admits(&[
            RelativeCommand::Post { side: 0, improve_ticks: -1, lots: 1 }, RelativeCommand::Post { side: 1, improve_ticks: -1, lots: 1 },
        ]));
        assert!(!candidates.admits(&[RelativeCommand::Post { side: 0, improve_ticks: -2, lots: 1 }]));
        let mut visited_deep = false;
        candidates.for_each(work, &mut |plan, _| {
            visited_deep |= plan.iter().any(|command| matches!(command, RelativeCommand::Post { improve_ticks: -1, .. }));
            Ok(())
        }).unwrap();
        assert!(visited_deep);
        // Stop after each feasible non-Keep plan, including midway through
        // a two-sided shell. Resumption must cover the same domain once.
        let mut baseline = Vec::new();
        candidates.for_each(work, &mut |plan, _| {
            if !plan.is_empty() { baseline.push(plan.to_vec()); }
            Ok(())
        }).unwrap();
        for stop in 1..baseline.len() {
            let count = std::cell::Cell::new(0);
            let mut cursor = [0; 4];
            candidates.for_each_from_until(&[], &mut cursor, work, &|| count.get() == stop,
                &|_| false, &|_| {}, &mut |plan, _| {
                    if !plan.is_empty() { count.set(count.get() + 1); }
                    Ok(())
                }).unwrap();
            let mut resumed = Vec::new();
            candidates.for_each_from_until(&[], &mut cursor, work, &|| false,
                &|_| false, &|_| {}, &mut |plan, _| {
                    if !plan.is_empty() { resumed.push(plan.to_vec()); }
                    Ok(())
                }).unwrap();
            assert_eq!(cursor, [0; 4]);
            assert_eq!(resumed, [&baseline[stop..], &baseline[..stop]].concat(), "stop {stop}");
        }
        // Lots that join 1 tick behind and never leave: the depth law
        // evolves a followed level there (a cut's domain holds it), but the
        // level has no invariant law, so a model reaction's domain does not
        // (the criterion of `untracked_level`), and an own level followed
        // there stays its tracked price.
        let stuck = crate::control::kernel::market_events::tests::queue_with_depth(vec![crate::control::model::DepthLevelEvidence {
            removed_lots: [0.0; 2], lot_seconds: [100.0; 2], added_lots: [400.0; 2], level_seconds: [100.0; 2],
        }]);
        let model = CandidateDomain::of(&observed, &Domain { depth: Domain::depth_in_model(Some(&stuck)), ..domain }, 1, &LotGrid, work).unwrap();
        assert!(deep(&model, 0).is_empty() && model.sides[0].lawless_prices == 1);
        let at_cut = CandidateDomain::of(&observed, &Domain { depth: Some((&stuck, [1, 1], DepthSource::Cut)), ..domain }, 1, &LotGrid, work).unwrap();
        assert_eq!(deep(&at_cut, 0), vec![-1]);
        let mut followed = state;
        followed.core.own_level[0] = Some(crate::control::kernel::joint_fill::OwnLevel { price_ticks: 99, lots: 2 });
        let tracked = CandidateDomain::of(&Observable::of(&followed), &Domain { depth: Domain::depth_in_model(Some(&stuck)), ..domain }, 1, &LotGrid, work).unwrap();
        assert_eq!(deep(&tracked, 0), vec![-1]);
        // No depth law: no deep price.
        let without = CandidateDomain::of(&observed, &Domain { depth: Domain::depth_in_model(None), ..domain }, 1, &LotGrid, work).unwrap();
        assert!(deep(&without, 0).is_empty() && deep(&without, 1).is_empty());
    }
}
