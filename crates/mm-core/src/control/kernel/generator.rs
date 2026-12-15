//! Shared sparse joint generator (final design §3, §4.2–4.3, §5.4).
//!
//! The canonical sparse Markov reward process: every canonical state z
//! reached from the exposure is its own row (`Representatives`), built once
//! from its own events. Every predicted event e and joint mark m at z (rate
//! λ_e(z) p(m|z,e)) has its changes applied in real order through the
//! private FIFO/command transitions of `joint_fill`; the frozen reference
//! policy reacts only when the Trader observes the event; the successor z'
//! is canonicalized (`canonical_generations`) and is its own row:
//!
//!   L_ij = Σ_{e,m} λ_e(z_i) p(m|z_i,e) 1{z'_π = z_j},  i ≠ j,
//!   L_ii = −Σ_{j≠i} L_ij,   b_i = Σ λ p g + running,
//!
//! Each mark carries self-financing cash. Utility is evaluated once on
//! cumulative cash at the cut's wealth. Requests are not cash charges.
//! Statistical counting rows carry cash and fill functionals.
//! A real self-loop (a successor equal to
//! its state) keeps its reward and price increment; the generator has no
//! virtual self-loops. A row whose event law or successor cannot be read is
//! marked Missing, never filled with zeros or a self-loop; rows the
//! resources leave unexpanded are Unbuilt, their values Unknown. No
//! probability mass is dropped. The flat opening race may integrate
//! out silent depth until a certified public exit, never for counting.
//!
//! T/C (§5.4) come from the same rows on a counting extension of the
//! target generation, by uniformization of the block system
//! g' = L g, w' = L w + L¹ g with L¹ the rate-weighted X increments of the
//! real marks (self-loop increments on the diagonal).

use super::joint_fill::{self, Change, EventPricing, State};
use crate::Result;
use crate::control::inventory::{SolverWork, reserve_solver_items};
use crate::control::interval::Interval;
use crate::control::reward::{CAPITAL_SECONDS, EconomicPrice, REQUESTS, ValueVector};
use crate::joint::control::OrderKey;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The model state of a canonical row: the private and public
/// coordinates of `joint_fill::State` with absolute time, cumulative fills
/// and accrued cash removed (they are not state axes), the phase of each
/// side's command clock (finite phase approximation of its answer law,
/// supplied by the event law) and the Funding cursor. Wealth is not a
/// state axis: rows are physical, and a decision reads the published cash
/// moments at its own reconciled wealth.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelState {
    /// Absorbing exit at a public packet with no identified successor.
    /// The other coordinates are the left limit unless resolved_exit is set.
    pub print_exit: bool,
    /// Right limit, with incoming execution cash already booked. No depth
    /// or receipt draw from this absorbing coordinate is admissible.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resolved_exit: bool,
    pub core: State,
    pub phase: [u8; 2],
    pub funding_cursor: usize,
}

/// Coordinates read by the frozen physical event law. Funding moves
/// between calendar segments and does not change the event prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalState {
    print_exit: bool, resolved_exit: bool,
    core: State,
    phase: [u8; 2],
}

impl PhysicalState {
    fn of(state: &ModelState) -> Self {
        Self { print_exit: state.print_exit, resolved_exit: state.resolved_exit, core: state.core, phase: state.phase }
    }

    fn prediction_state(self) -> ModelState {
        ModelState { print_exit: self.print_exit, resolved_exit: self.resolved_exit, core: self.core, phase: self.phase, funding_cursor: 0 }
    }
}

impl ModelState {
    /// The canonical physical identity used by event prediction. Wealth and
    /// the Funding cursor live in the value coordinate and never affect this
    /// key.
    fn physical_state(self, anchors: &[OrderKey]) -> PhysicalState {
        PhysicalState {
            print_exit: self.print_exit, resolved_exit: self.resolved_exit,
            core: canonical_generations(self.core, anchors),
            phase: self.phase,
        }
    }

    /// Strip clocks and fill counts for an uncounted state.
    pub(crate) fn normalized(core: State, phase: [u8; 2]) -> Self {
        Self::normalized_counts(core, phase, [None; 2])
    }

    /// `normalized` with the counted fills of each side (`Counting`): a
    /// count carries the `COUNT_FROZEN` bit once a freezing stop happened.
    pub(crate) fn normalized_counts(mut core: State, phase: [u8; 2], counts: [Option<u64>; 2]) -> Self {
        core.time = 0;
        core.fills = counts.map(|count| count.unwrap_or(0));
        core.sent_ns = [None; 2];
        Self { print_exit: false, resolved_exit: false, core, phase, funding_cursor: 0 }
    }

    /// Remove transient clocks and forecast counts, keeping the Funding cursor.
    pub(crate) fn without_transient(self) -> Self {
        let mut normalized = Self::normalized(self.core, self.phase);
        normalized.funding_cursor = self.funding_cursor;
        normalized.print_exit = self.print_exit;
        normalized.resolved_exit = self.resolved_exit;
        normalized
    }

    /// The exact identity of this state after generation renaming without
    /// counting anchors (`canonical_generations`): the form a canonical
    /// representation and a release table index it by.
    pub(crate) fn canonical(&self) -> Self {
        Self { print_exit: self.print_exit, resolved_exit: self.resolved_exit, core: canonical_generations(self.core, &identity_anchors(None)), phase: self.phase, funding_cursor: self.funding_cursor }
    }

    /// The counted fills of each side without the frozen bit, and whether
    /// the count is frozen.
    pub(crate) fn counts(&self) -> ([u64; 2], bool) {
        (self.core.fills.map(|count| count & !COUNT_FROZEN), self.core.fills.iter().any(|count| count & COUNT_FROZEN != 0))
    }
}

/// Exact identity canonicalization of a model state's order generations
/// (alpha-renaming). The Core's identities are untouched: only the
/// generator's successor states are renamed (`apply_mark`).
///
/// The model reads a generation only through three relations, and a
/// constant: equality (`OrderKey` matches of fills, receipts, the ahead
/// bound, the seen remainder, an Amend's `previous_generation`), order
/// (`previous_generation < key.generation`), the successor `g + 1` a
/// reference Amend creates from the working order (`reference::materialize`)
/// and the generation 1 of a reference Post. A counting extension also
/// compares fills with its targets' generations, held outside the state.
///
/// For each order id the generations the state references, with the
/// anchors (1 and the counting targets of that id), are renamed by an
/// order-preserving map g ↦ c(g) that fixes every anchor, keeps the
/// generations at and below the last anchor as they are, and above it keeps
/// adjacent generations adjacent (c = c(prev) + 1) and closes every larger
/// gap to 2 (c = c(prev) + 2). Equality and order are preserved by any
/// order-preserving injection; whether g + 1 coincides with a referenced
/// generation is preserved because adjacency is; the anchors are fixed.
/// So with g the renaming, F(gz, ge) = gF(z, e) and r(gz, ge) = r(z, e):
/// renamed states have the same transitions, rewards, observations and
/// counts. The map is idempotent (its own image is already in that form).
/// An Amend chain grows the generation without bound; renamed, a state that
/// differs only by the chain's length is one state.
pub(crate) fn canonical_generations(mut core: State, anchors: &[OrderKey]) -> State {
    use std::collections::{BTreeMap as Map, BTreeSet as Set};
    let mut referenced: Map<u64, Set<u64>> = Map::new();
    {
        let mut note = |key: OrderKey| { referenced.entry(key.id).or_default().insert(key.generation); };
        let command = |command: &joint_fill::PendingCommand, note: &mut dyn FnMut(OrderKey)| {
            note(command.key);
            if let joint_fill::CommandKind::Amend { previous_generation } = command.kind {
                note(OrderKey { id: command.key.id, generation: previous_generation });
            }
        };
        for side in 0..2 {
            if let Some(order) = core.orders[side] { note(order.key) }
            if let Some(pending) = &core.pending[side] { command(pending, &mut note) }
            if let Some(deferred) = &core.deferred[side] { command(&deferred.command, &mut note) }
            if let Some((key, _)) = core.ahead_bound[side] { note(key) }
            if let Some((key, _)) = core.seen_remaining[side] { note(key) }
            if let Some(unreported) = &core.unreported[side] { note(unreported.view.key) }
        }
        if let Some(reduce) = &core.reduce { command(&reduce.command, &mut note) }
    }
    if referenced.is_empty() {
        return core;
    }
    let mut maps: Map<u64, Map<u64, u64>> = Map::new();
    let mut identity = true;
    for (id, generations) in &referenced {
        let fixed: Set<u64> = std::iter::once(1).chain(anchors.iter().filter(|key| key.id == *id).map(|key| key.generation)).collect();
        let last_anchor = *fixed.iter().next_back().expect("1 is an anchor");
        let mut map = Map::new();
        let (mut previous, mut canonical) = (last_anchor, last_anchor);
        for &generation in generations {
            if generation <= last_anchor {
                map.insert(generation, generation);
                continue;
            }
            canonical += if generation == previous + 1 { 1 } else { 2 };
            previous = generation;
            identity &= canonical == generation;
            map.insert(generation, canonical);
        }
        maps.insert(*id, map);
    }
    if identity {
        return core;
    }
    let rename = |key: OrderKey| OrderKey { id: key.id, generation: maps[&key.id][&key.generation] };
    let command = |command: &mut joint_fill::PendingCommand| {
        if let joint_fill::CommandKind::Amend { previous_generation } = &mut command.kind {
            *previous_generation = maps[&command.key.id][previous_generation];
        }
        command.key = rename(command.key);
    };
    for side in 0..2 {
        if let Some(order) = &mut core.orders[side] { order.key = rename(order.key) }
        if let Some(pending) = &mut core.pending[side] { command(pending) }
        if let Some(deferred) = &mut core.deferred[side] { command(&mut deferred.command) }
        if let Some((key, _)) = &mut core.ahead_bound[side] { *key = rename(*key) }
        if let Some((key, _)) = &mut core.seen_remaining[side] { *key = rename(*key) }
        if let Some(unreported) = &mut core.unreported[side] { unreported.view.key = rename(unreported.view.key) }
    }
    if let Some(reduce) = &mut core.reduce { command(&mut reduce.command) }
    core
}

/// The generations a canonicalization must keep (`canonical_generations`):
/// the counting targets, compared with fills from outside the state.
fn identity_anchors(counting: Option<Counting>) -> Vec<OrderKey> {
    counting.map_or_else(Vec::new, |counting| counting.targets.iter().flatten().map(|target| target.generation).collect())
}

/// The bit of a counted-fills coordinate that marks the count frozen by a
/// `StopRule::FreezeCountAtFirstPrintOrShift` stop (counts stay far below it).
pub(crate) const COUNT_FROZEN: u64 = 1 << 63;

/// What the Trader can observe of a model state: the reference policy
/// reads only this. A side with a command in flight shows its order as
/// unknown, whether or not the command's effect has happened: before the
/// receipt the Trader cannot tell a Cancel or Amend that took effect from
/// one that has not (the order gone or replaced vs still resting), nor a
/// Post that took effect from one that has not. Fitted command phases and
/// queue positions are latent and not shown, so observation-equivalent
/// latent states share one decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observable {
    pub condition: usize,
    pub inventory: i64,
    pub economic_bbo_atoms: Option<[i64; 2]>,
    /// The public external lots at each best level.
    pub touch_lots: [Option<u64>; 2],
    /// The public level at each side's own price behind the best.
    pub own_level: [Option<joint_fill::OwnLevel>; 2],
    pub official_mark_exact_atoms: Option<i128>,
    /// The Mark above is a forecast rounded up to a half atom.
    pub rounded_mark: bool,
    pub orders: [Option<joint_fill::Order>; 2],
    pub in_flight: [Option<joint_fill::PendingCommand>; 2],
    pub waiting: [Option<joint_fill::DeferredCommand>; 2],
    /// The policy memory of each side's shown order: the observable upper
    /// bound on the lots ahead of it (`joint_fill::State::ahead_bound`);
    /// None without a shown order or a bound for it.
    pub ahead_bound: [Option<u64>; 2],
    /// The Trader's known remainder of each side's order, shown or under a
    /// Cancel or Amend in flight (`joint_fill::State::seen_remaining`); None
    /// without such an order.
    pub own_remaining: [Option<u64>; 2],
    /// A protective reduction in flight (`joint_fill::State::reduce`),
    /// answered or not: the Trader sees its own command outstanding until
    /// its report, never whether or how much it executed.
    pub reducing: bool,
}

impl Observable {
    pub(crate) fn of(state: &ModelState) -> Self {
        let core = &state.core;
        let mut orders = core.orders;
        let mut inventory = core.inventory;
        for side in 0..2 {
            // Unreported fills: the Trader still sees the order as it last
            // saw it, and the position before them.
            if let Some(unreported) = core.unreported[side] {
                let lots = i64::try_from(unreported.lots).unwrap_or(i64::MAX);
                inventory = if side == 0 { inventory.saturating_sub(lots) } else { inventory.saturating_add(lots) };
                orders[side] = Some(match orders[side] {
                    Some(order) if order.key.id == unreported.view.key.id => joint_fill::Order {
                        remaining: order.remaining.saturating_add(unreported.lots), ..order
                    },
                    _ => unreported.view,
                });
            }
            if core.pending[side].is_some() || core.awaiting_receipt[side].is_some() {
                orders[side] = None;
            }
            // The true queue ahead is latent (§3 FIFO, §4.1): the Trader
            // holds only a belief of it, so the policy never reads it.
            if let Some(order) = &mut orders[side] {
                order.ahead = 0;
            }
        }
        // An executed reduction not yet reported: the Trader still sees the
        // position before it.
        if let Some(reduce) = core.reduce
            && let Some(executed) = reduce.executed
        {
            let lots = i64::try_from(executed).unwrap_or(i64::MAX);
            inventory = if reduce.side == 0 { inventory.saturating_sub(lots) } else { inventory.saturating_add(lots) };
        }
        let ahead_bound = std::array::from_fn(|side| {
            let order = orders[side]?;
            core.ahead_bound[side].filter(|(key, _)| *key == order.key).map(|(_, lots)| lots)
        });
        Self {
            condition: core.market,
            inventory,
            economic_bbo_atoms: core.economic_bbo_atoms,
            touch_lots: core.touch_lots,
            own_level: core.own_level,
            official_mark_exact_atoms: core.official_mark_exact_atoms,
            rounded_mark: core.rounded_mark,
            orders,
            // An Amend's requested size as the Trader sent it: fills netted
            // from it are unreported until the report (§4.3).
            in_flight: std::array::from_fn(|side| core.pending[side].map(|mut command| {
                if let (Some(unreported), Some(requested)) = (core.unreported[side], command.replacement.as_mut())
                    && unreported.view.key.id == command.key.id
                {
                    requested.lots = requested.lots.saturating_add(unreported.netted[0]);
                }
                command
            })),
            waiting: std::array::from_fn(|side| core.deferred[side].map(|mut waiting| {
                if let (Some(unreported), Some(requested)) = (core.unreported[side], waiting.command.replacement.as_mut())
                    && unreported.view.key.id == waiting.command.key.id
                {
                    requested.lots = requested.lots.saturating_add(unreported.netted[1]);
                }
                waiting
            })),
            ahead_bound,
            reducing: core.reduce.is_some(),
            own_remaining: std::array::from_fn(|side| {
                let (key, lots) = core.seen_remaining[side]?;
                let shown = orders[side].is_some_and(|order| order.key.id == key.id);
                let hidden = core.pending[side].is_some_and(|command| command.key.id == key.id
                    && matches!(command.kind, joint_fill::CommandKind::Cancel | joint_fill::CommandKind::Amend { .. }));
                (shown || hidden).then_some(lots)
            }),
        }
    }

    /// The deterministic transition of the policy memory at an event the
    /// Trader observes (maintainer decision of 2026-12-09: the minimal
    /// observable memory of a belief that moves future action values). Per
    /// side, with the order the Trader sees working there:
    /// - the external lots it can compute at the order's price, displayed
    ///   less its own believed remainder (the external lots less its own
    ///   unreported fills there), at the best (`touch_lots`) or at the
    ///   tracked level behind it (`own_level`);
    /// - a fill of the order the Trader has seen reported (the remainder it
    ///   sees falls from `before`) means the order reached the front: the
    ///   bound is 0 from then on (the Core's `reached` rule);
    /// - otherwise the bound becomes the running minimum of those lots since the
    ///   Trader first saw this order generation working (later arrivals
    ///   join behind it, so the lots ahead only fall and every displayed
    ///   external quantity at the price bounds them); a level it cannot see
    ///   leaves the bound as it was;
    /// - while a command on the order is in flight the Trader cannot tell
    ///   whether the order still works, so only a private fill report
    ///   can lower that generation's bound to zero; a
    ///   side with no order it sees, or another generation, has no bound
    ///   of the old one.
    /// It reads no latent coordinate: queue positions, command phases,
    /// hidden effects and unreported fills enter only through what the
    /// Trader sees, so observation-equivalent latent states keep equal
    /// memories.
    ///
    /// This is the Core's `OrderBelief::same_level_ahead_lots` on external
    /// lots: the Core keeps the displayed level including its own order,
    /// so at the cut (`pipeline::core_cut_state`) its bound is converted by
    /// subtracting the order's own displayed remainder.
    pub(crate) fn observe(before: &State, core: &mut State, tick_atoms: i64) {
        let seen_before = Self::of(&ModelState::normalized(*before, [0; 2])).orders;
        let view = Self::of(&ModelState::normalized(*core, [0; 2]));
        // The known remainder: a shown order's; under a Cancel or Amend in
        // flight, the last one less the fills reported since (every fill
        // waits unreported until its report, `Change::Report`, or the
        // command's accepted receipt).
        for side in 0..2 {
            core.seen_remaining[side] = match view.orders[side] {
                Some(order) => Some((order.key, order.remaining)),
                None => core.seen_remaining[side].filter(|(key, _)| core.pending[side]
                    .is_some_and(|command| command.key.id == key.id)).map(|(key, lots)| {
                        // An immediate Report can clear both the previous
                        // backlog and a new Serve in this very packet.
                        // With no report, the new fill cancels exactly
                        // against the increase in the hidden backlog.
                        let unreported = |state: &State| state.unreported[side]
                            .filter(|unreported| unreported.view.key.id == key.id).map_or(0, |unreported| unreported.lots);
                        let executed = core.fills[side].saturating_sub(before.fills[side]);
                        let reported = unreported(before).saturating_add(executed).saturating_sub(unreported(core));
                        (key, lots.saturating_sub(reported))
                    }),
            };
        }
        for side in 0..2 {
            let Some(order) = view.orders[side] else {
                let in_flight_on_bound = core.pending[side].zip(core.ahead_bound[side])
                    .is_some_and(|(command, (key, _))| command.key.id == key.id);
                if let Some(((key, now), (previous, then))) = core.seen_remaining[side].zip(before.seen_remaining[side])
                    && key == previous && now < then
                {
                    core.ahead_bound[side] = Some((key, 0));
                } else if !in_flight_on_bound {
                    core.ahead_bound[side] = None;
                }
                continue;
            };
            let at_best = core.economic_bbo_atoms
                .zip(order.price_ticks.checked_mul(tick_atoms))
                .is_some_and(|(bbo, price)| bbo[side] == price);
            let displayed = core.own_level[side]
                .filter(|level| level.price_ticks == order.price_ticks).map(|level| level.lots)
                .or_else(|| core.touch_lots[side].filter(|_| at_best));
            let unreported = core.unreported[side]
                .filter(|unreported| unreported.view.key.id == order.key.id)
                .map_or(0, |unreported| unreported.lots);
            let seen = displayed.map(|lots| lots.saturating_sub(unreported));
            let previous = core.ahead_bound[side].filter(|(key, _)| *key == order.key).map(|(_, lots)| lots);
            let reported_fill = seen_before[side]
                .is_some_and(|earlier| earlier.key == order.key && order.remaining < earlier.remaining);
            if reported_fill {
                core.ahead_bound[side] = Some((order.key, 0));
                continue;
            }
            core.ahead_bound[side] = match (previous, seen) {
                (Some(bound), Some(lots)) => Some((order.key, bound.min(lots))),
                (Some(bound), None) => Some((order.key, bound)),
                (None, Some(lots)) => Some((order.key, lots)),
                (None, None) => None,
            };
        }
    }
}

/// One joint mark of a predicted event: its changes in their real order,
/// the successor public condition leaf and command phases, and whether
/// the Trader observes it (a public stream message or a private report).
#[derive(Clone, Debug)]
pub(crate) struct JointMark {
    /// Apply the mark and book execution before stopping, without drawing
    /// post-event depths, report delays or another policy action.
    pub cash_exit: bool,
    /// Projected opening only. A strict through-print serves the entire
    /// side for every possible hidden queue, including compound arrivals.
    pub swept: [bool; 2],
    /// Positive ordinal of the external print before private service,
    /// depth and receipt splitting. Local to this event. Zero means
    /// unidentifiable (including compounded packets), hence no tilt.
    pub driver: usize,
    /// External price displacement in ticks before the FIFO projection.
    /// Read only when combining simultaneous trade labels.
    pub demand_delta: [i64; 2],
    pub probability: f64,
    pub changes: Vec<Change>,
    pub condition: usize,
    pub phase: Option<[u8; 2]>,
    pub observed: bool,
}

/// One event channel at a state: its rate per second and its joint mark
/// law, normalized over the same support.
#[derive(Clone, Debug)]
pub(crate) struct PredictedEvent {
    pub rate: f64,
    pub marks: Vec<JointMark>,
}

/// Immutable canonical events. Translate only the changes consumed by
/// the physical successor or the conditional fill response.
pub(crate) struct Prediction {
    // On a template hit, the contiguous trade and decay events consume
    // the current leaf's rates. The shared marks are never mutated.
    pub hawkes: Option<(usize, Arc<[f64]>)>,
    pub events: std::sync::Arc<Vec<PredictedEvent>>,
    pub shift: Option<super::joint_fill::PriceShift>,
}

/// The frozen reference policy: after an observed event, the command
/// intents it sends from the observable belief alone.
pub(crate) trait ReactivePolicy {
    fn react(&self, observed: &Observable) -> Result<Vec<Change>>;

    fn finite_commitment(&self) -> bool { false }

    fn wealth_is_final(&self, _state: &State) -> bool {
        false
    }

    fn continuation_state(&self, state: ModelState) -> ModelState {
        state
    }
}

/// The discrete responsibility structure of one side.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) enum CommandShape {
    Post,
    Cancel,
    Amend,
    Reduce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct SideDuty {
    pub working: bool,
    pub in_flight: Option<CommandShape>,
    pub effect_known: Option<joint_fill::CommandOutcome>,
    pub waiting: Option<CommandShape>,
    /// Fills of the side whose report has not arrived.
    pub unreported: bool,
    /// The Trader holds an observable bound on the lots ahead of the order
    /// working there (`State::ahead_bound` of its generation): a working
    /// order without one is a different responsibility from one whose
    /// bound is 0 (two values, no expansion).
    pub bounded: bool,
}

/// The responsibility of an in-flight protective reduction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct ReduceDuty {
    pub side: usize,
    pub executed: bool,
    /// A market reduction (swept through the depth law), not a touch-limit
    /// IOC: the two execute by different laws.
    pub market: bool,
}

/// A class of states that never mix: the order/command structure of both
/// sides, the public condition leaf, the signed inventory and the counted
/// fills of a counting extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClassKey {
    pub duties: [SideDuty; 2],
    /// The protective reduction in flight: its order side and whether it
    /// has executed (awaiting its report).
    pub reduce: Option<ReduceDuty>,
    pub condition: usize,
    pub inventory: i64,
    pub counted: [u64; 2],
}

fn shape(kind: joint_fill::CommandKind) -> CommandShape {
    match kind {
        joint_fill::CommandKind::Post => CommandShape::Post,
        joint_fill::CommandKind::Cancel => CommandShape::Cancel,
        joint_fill::CommandKind::Amend { .. } => CommandShape::Amend,
        joint_fill::CommandKind::Reduce => CommandShape::Reduce,
    }
}

impl ClassKey {
    pub(crate) fn of(state: &ModelState) -> Self {
        let core = &state.core;
        let duty = |side: usize| SideDuty {
            working: core.orders[side].is_some(),
            in_flight: core.pending[side].map(|command| shape(command.kind)),
            effect_known: core.awaiting_receipt[side].map(|receipt| receipt.outcome),
            waiting: core.deferred[side].map(|waiting| shape(waiting.command.kind)),
            unreported: core.unreported[side].is_some(),
            bounded: core.orders[side].zip(core.ahead_bound[side]).is_some_and(|(order, (key, _))| order.key == key),
        };
        Self {
            duties: [duty(0), duty(1)],
            reduce: core.reduce.map(|reduce| ReduceDuty {
                side: reduce.side,
                executed: reduce.executed.is_some(),
                market: reduce.command.replacement.is_some_and(|order| order.price_ticks == 0),
            }),
            condition: core.market,
            inventory: core.inventory,
            counted: core.fills,
        }
    }
}

/// One lightweight anchor in a relative family. The relative state is
/// a storage key only. No law, policy or ledger sees a synthetic price.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    family: usize,
    shape: Arc<PhysicalState>,
    back: joint_fill::PriceShift,
    lot_unit: i128,
    pub funding_cursor: usize,
    pub exposure: f64,
}

impl Node {
    pub(crate) fn state(&self) -> ModelState {
        let core = if self.back.ticks == 0 { self.shape.core } else {
            self.back.state_in_units(self.shape.core, self.lot_unit)
                .expect("immutable price anchor verified before admission")
        };
        ModelState { print_exit: self.shape.print_exit, resolved_exit: self.shape.resolved_exit, core, phase: self.shape.phase, funding_cursor: self.funding_cursor }
    }

    pub(crate) fn counts(&self) -> [u64; 2] { self.shape.core.fills }
}

type Coordinate = (usize, i64, usize); // family, bid ticks, calendar cursor

#[derive(Clone, Debug, Default)]
pub(crate) struct Representatives {
    pub nodes: Vec<Node>,
    // One allocation per relative structure. The map value is the
    // first node's index, stable across vector growth and cloning.
    families: BTreeMap<Arc<PhysicalState>, usize>,
    coordinates: BTreeMap<Coordinate, usize>,
    anchors: Vec<OrderKey>,
    tick_atoms: i64,
    lot_unit: i128,
}

impl Representatives {
    pub(crate) fn physical_states(&self) -> usize {
        let mut prior = None;
        let mut count = 0;
        for &(family, ticks, _) in self.coordinates.keys() {
            if prior != Some((family, ticks)) { count += 1; }
            prior = Some((family, ticks));
        }
        count
    }

    pub(crate) fn relative_states(&self) -> usize { self.families.len() }

    fn translated_target(&self, target: usize, offset: i64) -> Option<usize> {
        if offset == 0 { return Some(target); }
        let node = self.nodes.get(target)?;
        let ticks = node.back.ticks.checked_add(offset)?;
        self.coordinates.get(&(node.family, ticks, node.funding_cursor)).copied()
    }

    pub(crate) fn priced(economics: &RowEconomics<'_>, counting: Option<Counting>) -> Result<Self> {
        let contract = economics.pricing.contract;
        let lot_unit = i128::from(contract.units().lot).checked_mul(contract.notional_multiplier()?)
            .ok_or("price family settlement scale overflow")?;
        Ok(Self { tick_atoms: economics.tick_atoms, lot_unit, anchors: identity_anchors(counting),
            ..Self::default() })
    }

    /// Factor the canonical successor BEFORE any heap allocation. A
    /// noninvertible translation (e.g. a limit reduction landing on the
    /// market sentinel) is represented absolutely. Zero offset always
    /// denotes the stored core itself, so this fallback is injective.
    fn factor(&self, state: &ModelState) -> (PhysicalState, i64) {
        let physical = state.physical_state(&self.anchors);
        let Some([bid, _]) = physical.core.economic_bbo_atoms else { return (physical, 0) };
        let tick_atoms = self.tick_atoms;
        if tick_atoms <= 0 || bid <= 0 || bid % tick_atoms != 0 { return (physical, 0); }
        let ticks = bid / tick_atoms;
        let shift = joint_fill::PriceShift { ticks: -ticks, tick_atoms };
        let Ok(core) = shift.state_in_units(physical.core, self.lot_unit) else { return (physical, 0) };
        let back = joint_fill::PriceShift { ticks, tick_atoms };
        if back.state_in_units(core, self.lot_unit).ok() != Some(physical.core) {
            return (physical, 0);
        }
        (PhysicalState { core, ..physical }, ticks)
    }

    pub(crate) fn index(&self, state: &ModelState) -> Option<usize> {
        let (shape, ticks) = self.factor(state);
        let family = *self.families.get(&shape)?;
        self.coordinates.get(&(family, ticks, state.funding_cursor)).copied()
    }

    pub(crate) fn admit(&mut self, state: &ModelState, work: &mut dyn SolverWork) -> Result<usize> {
        self.register(state, Some((work, false)))
    }

    fn slot_bytes(new_family: bool) -> usize {
        use std::mem::size_of;
        // B-tree occupancy, Arc counters, and geometric node buffer growth.
        2 * size_of::<Node>() + 3 * size_of::<(Coordinate, usize)>() + size_of::<Option<Interval>>()
            + if new_family { size_of::<PhysicalState>() + 2 * size_of::<usize>()
                + 3 * size_of::<(Arc<PhysicalState>, usize)>() } else { 0 }
    }

    fn register(&mut self, state: &ModelState, admission: Option<(&mut dyn SolverWork, bool)>) -> Result<usize> {
        let (shape, ticks) = self.factor(state);
        let index = self.nodes.len();
        let existing = self.families.get(&shape).copied();
        let family = existing.unwrap_or(index);
        let key = (family, ticks, state.funding_cursor);
        if let Some(&row) = self.coordinates.get(&key) { return Ok(row); }
        if index >= STOPPED { return Err("generator row count overflow".into()); }
        if let Some((work, finishing)) = admission {
            let bytes = Self::slot_bytes(existing.is_none());
            if finishing { work.reserve_memory(bytes)?; } else { work.reserve(bytes)?; }
        }
        let shape = if let Some(first) = existing {
            Arc::clone(&self.nodes[first].shape)
        } else {
            let shared = Arc::new(shape);
            self.families.insert(Arc::clone(&shared), index);
            shared
        };
        self.nodes.push(Node { family, shape, back: joint_fill::PriceShift { ticks, tick_atoms: self.tick_atoms },
            lot_unit: self.lot_unit, funding_cursor: state.funding_cursor, exposure: 0.0 });
        self.coordinates.insert(key, index);
        Ok(index)
    }

    fn reserve_final_destination(work: &mut dyn SolverWork) -> Result<()> {
        work.reserve_memory(Self::slot_bytes(true))
    }

    /// Add one conditional exposure point with weight ω > 0 to its row
    /// (opened if needed). The same state twice adds its weights.
    pub(crate) fn add_exposure(&mut self, state: ModelState, weight: f64, work: &mut dyn SolverWork) -> Result<usize> {
        if !(weight.is_finite() && weight > 0.0) {
            return Err("generator exposure weight must be positive and finite".into());
        }
        let mut normalized = ModelState::normalized_counts(state.core, state.phase, state.core.fills.map(Some));
        normalized.funding_cursor = state.funding_cursor;
        if state != normalized {
            return Err("generator exposure point carries coordinates that are not state axes".into());
        }
        let index = self.admit(&state, work)?;
        self.nodes[index].exposure += weight;
        if !self.nodes[index].exposure.is_finite() {
            return Err("generator exposure weight overflow".into());
        }
        Ok(index)
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Heap bytes of the representation (memory accounting of a resident
    /// release): Vec buffers exactly, the B-tree by its bound
    /// (`inventory::btree_heap`).
    pub(crate) fn heap_bytes(&self) -> u64 {
        use crate::control::inventory::{btree_heap, vec_heap};
        let payload = std::mem::size_of::<PhysicalState>() + 2 * std::mem::size_of::<usize>();
        vec_heap(&self.nodes).saturating_add(btree_heap(&self.families))
            .saturating_add(btree_heap(&self.coordinates)).saturating_add(vec_heap(&self.anchors))
            .saturating_add((payload as u64).saturating_mul(self.families.len() as u64))
    }
}

/// Counting extension for T/C (§5.4): the fills of one target generation
/// per side — one side, or both for the joint law of (F_b, F_a) — each
/// capped at the largest count its consumer reads (the order's real lots
/// for a joint product). Fills of any other generation are not counted
/// (a target's count stops when it ends). The stopping rule says what the
/// first public print or touch move does to the count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Counting {
    pub targets: [Option<CountTarget>; 2],
    pub stop: StopRule,
    /// Also build the rows' response to the private fill price tilt at the
    /// law's θ⁰ (`JointRows::tilt_response`): ∂L/∂θ_s and ∂L¹/∂θ_s.
    pub tilt_response: bool,
}

/// One side's counted generation and its cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CountTarget {
    pub generation: OrderKey,
    pub cap: u64,
}

impl Counting {
    /// One side's count.
    pub(crate) fn one(side: usize, generation: OrderKey, cap: u64, stop: StopRule) -> Self {
        let mut targets = [None; 2];
        targets[side] = Some(CountTarget { generation, cap });
        Self { targets, stop, tilt_response: false }
    }

    /// Both sides' counts (the joint law): only for two real exposures.
    pub(crate) fn both(bid: CountTarget, ask: CountTarget, stop: StopRule) -> Self {
        Self { targets: [Some(bid), Some(ask)], stop, tilt_response: false }
    }

    /// The same count with the rows' tilt response built too.
    pub(crate) fn with_tilt_response(self) -> Self {
        Self { tilt_response: true, ..self }
    }
}

/// The stopping set of a counting extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopRule {
    /// The first public print or public touch move ends it, or the horizon
    /// if earlier. A public event carries its economic BBO (a print always
    /// does, unchanged or not; a shift moves it); a mark that resolves an
    /// own command (its effect, receipt or reduction) is not a public event
    /// even when the own order improves or vacates the best. The chain
    /// stops there: the successor is an absorbing row per count (the count
    /// and the X increment of the stopping mark itself are kept).
    FirstPrintOrShift,
    /// The same first public event freezes the count (the fills of that
    /// event's mark included) but not the chain: the market, the position
    /// and X keep evolving to the fixed horizon, so the companion reads
    /// E[ΔX(cut → horizon) · f(F)] with F the frozen count.
    FreezeCountAtFirstPrintOrShift,
}

fn is_public_event(mark: &JointMark) -> bool {
    let own = mark.changes.iter().any(|change| matches!(change,
        Change::Resolve { .. } | Change::Receipt { .. } | Change::Reduction { .. }));
    !own && mark.changes.iter().any(|change| matches!(change, Change::EconomicBbo(_)))
}

/// Targets at or above this index name the absorbing stopped row of the
/// counted pair during a build: STOPPED + bid·(ask cap + 1) + ask.
const STOPPED: usize = usize::MAX / 2;

fn stopped_index(counts: [u64; 2], counting: &Counting) -> Result<usize> {
    let span = counting.targets[1].map_or(1, |target| target.cap.saturating_add(1));
    let code = counts[0].checked_mul(span).and_then(|code| code.checked_add(counts[1]))
        .and_then(|code| usize::try_from(code).ok()).ok_or("stopped count overflow")?;
    STOPPED.checked_add(code).ok_or_else(|| "stopped count overflow".into())
}

fn stopped_counts(target: usize, counting: &Counting) -> [u64; 2] {
    let code = (target - STOPPED) as u64;
    let span = counting.targets[1].map_or(1, |target| target.cap.saturating_add(1));
    [code / span, code % span]
}

/// Economic inputs of the rows: event pricing, the price tick, and the calendar segment start
/// the fee schedule and reserves are read at.
pub(crate) struct RowEconomics<'a> {
    pub pricing: EventPricing<'a>,
    pub tick_atoms: i64,
    pub segment_ns: u64,
}

impl<'a> RowEconomics<'a> {
    /// The economics of ordinary rows at a segment starting `segment_ns`:
    /// the official Maker schedule usable then, with the private booked-fee
    /// residual measured under that same schedule (`MakerFee::
    /// with_fee_residual_law`; a residual of another schedule is not
    /// applied), no taker. Also returns the last instant (ns, exclusive) the
    /// schedule is usable, None when it has no expiry: rows priced on it
    /// must not be reused past it.
    pub(crate) fn ordinary(
        contract: &'a crate::contracts::Contract, model: &crate::control::model::Model,
        tick_atoms: i64, segment_ns: u64,
    ) -> Result<(Self, Option<u64>)> {
        let maker_fee = crate::control::reward::MakerFee::new(contract, segment_ns)?
            .with_fee_residual_law(&model.execution.fee_residual)?;
        Ok((Self {
            pricing: EventPricing { contract, maker_fee, taker_fee: None },
            tick_atoms, segment_ns,
        }, fee_schedule_until(contract, segment_ns)?))
    }

    /// The disposal segment's economics: the same Maker law as `ordinary`
    /// and the official taker fee of the same schedule (the authorized
    /// disposal's reductions take liquidity; no private Maker residual on
    /// taker executions). Same usable-until instant.
    pub(crate) fn disposal(
        contract: &'a crate::contracts::Contract, model: &crate::control::model::Model,
        tick_atoms: i64, segment_ns: u64,
    ) -> Result<(Self, Option<u64>)> {
        let (mut economics, until) = Self::ordinary(contract, model, tick_atoms, segment_ns)?;
        economics.pricing.taker_fee = Some(crate::control::reward::MakerFee::taker(contract, segment_ns)?);
        Ok((economics, until))
    }
}

/// The instant (ns) the fee schedule usable at `at_ns` stops being usable,
/// None when it does not expire.
fn fee_schedule_until(contract: &crate::contracts::Contract, at_ns: u64) -> Result<Option<u64>> {
    let fees = contract.fee_schedule.as_ref()
        .filter(|fees| fees.usable_at(at_ns / 1_000_000))
        .ok_or("no eligible official fee schedule")?;
    fees.expires_ms.map(|ms| ms.checked_mul(1_000_000).ok_or_else(|| "fee schedule expiry overflow".into())).transpose()
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RowStatus {
    Built,

    /// The event law or a successor could not be read; the row is absent
    /// and every value depending on it is unavailable.
    Missing(String),
    /// First unresolved print before a delayed Post takes effect.
    StoppedPrint,
    /// The work budget stopped before this row was built.
    Unbuilt,
}

/// The sparse generator, rewards and (on request) the X increment block L¹
/// of one build. Off-diagonal entries are CSR by row; the diagonal is
/// separate.
#[derive(Clone, Debug)]
pub(crate) struct JointRows {
    /// Monetary marks aggregated by physical successor.
    reward_rows: Option<Vec<crate::control::value::reward_moments::RewardRow>>,
    pub row_start: Vec<usize>,
    pub column: Vec<usize>,
    pub rate: Vec<f64>,
    pub diagonal: Vec<f64>,
    /// Reward rate b_i with its enclosure: cash per second.
    pub reward: Vec<Interval>,
    /// Unscored components of b_i: profit, running risk, resources.
    pub components: Vec<ValueVector>,
    /// L¹: rate-weighted X increments in ticks, CSR off-diagonal plus the
    /// diagonal of real self-loops. Built with a counting extension.
    pub price_increment: Option<Coupling>,
    pub status: Vec<RowStatus>,
    /// A certified enclosure for an unexpanded row's value throughout the
    /// release horizon. Such rows are absorbing leaves in value projection.
    /// No enclosure means the row remains Unknown.
    pub boundary_value: Vec<Option<Interval>>,
    /// The counted pair (bid, ask) of each absorbing stopped row, appended
    /// after the state rows (a counting extension with an absorbing stop).
    pub stopped: Vec<[u64; 2]>,
    /// Per side s (own bids, own asks): the rows' derivatives in the
    /// private fill price tilt θ_s at the law's θ⁰ (`Counting::tilt_response`),
    /// on the same projection and integration weights as L and L¹.
    pub tilt_response: Option<[TiltCoupling; 2]>,
}

/// ∂L/∂θ_s (`rate`: off-diagonal on L's pattern, diagonal minus their sum,
/// so its rows sum to zero) and ∂L¹/∂θ_s (`increment`: off-diagonal and the
/// self-loop diagonal), the couplings of the tilt response chain
/// (`moments::signed_chain`).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TiltCoupling {
    pub rate: Coupling,
    pub increment: Coupling,
}

/// A coupling block K of a signed block system [[L, 0], [K, L]]: CSR
/// off-diagonal entries and a diagonal (§5.4: L¹, or a derivative ∂L).
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Coupling {
    pub row_start: Vec<usize>,
    pub column: Vec<usize>,
    pub value: Vec<f64>,
    pub diagonal: Vec<f64>,
}

fn price(state: &State) -> Result<Option<EconomicPrice>> {
    state.economic_bbo_atoms.map(|[bid, ask]| EconomicPrice::from_bbo_atoms(bid, ask)).transpose()
}

fn x_ticks(state: &State, tick_atoms: i64) -> Option<f64> {
    state.economic_bbo_atoms.map(|[bid, ask]| (bid as f64 + ask as f64) / (2.0 * tick_atoms as f64))
}

/// The Official Mark rounded up to a price atom, the price the margin of
/// a state is bounded at.
fn margin_mark_atoms(state: &State) -> Result<Option<i64>> {
    let Some(exact) = state.official_mark_exact_atoms else { return Ok(None) };
    let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
    let atoms = exact.div_euclid(scale) + i128::from(exact.rem_euclid(scale) != 0);
    i64::try_from(atoms).map(Some).map_err(|_| "Official Mark atoms overflow".into())
}

#[derive(Clone)]
struct Successor {
    state: ModelState,
    reward: ValueVector,
    maker: Interval,
    x_increment: f64,
}

#[derive(Clone)]
struct PhysicalSuccessor {
    state: PhysicalState,
    reward: ValueVector,
    maker: Interval,
    x_increment: f64,
}

/// The frozen reference has no observation of future free wallet cash.
/// For an opening amendment use only the reservation already held by
/// the same generation. Declining an increase means Keep, before Send:
/// the old queue, fills, liabilities and any pending receipts survive.
/// This is not the live candidate filter or a simulated venue receipt.
fn reuses_opening_reserve(view: &Observable, change: Change, economics: &RowEconomics<'_>) -> Result<bool> {
    use joint_fill::CommandKind;
    let Change::Send { side, command } = change else { return Ok(true) };
    if matches!(command.kind, CommandKind::Cancel | CommandKind::Reduce) { return Ok(true); }
    let order = command.replacement.ok_or("Unknown: missing reference order")?;
    let direction = match side {
        0 => 1,
        1 => -1,
        _ => return Err("Unknown: invalid reference side".into()),
    };
    // Inventory absorption consumes a closing commitment. Execution fees
    // remain in the actual fill cash, including after a late report.
    if !view.reducing && i128::from(view.inventory) * i128::from(direction) + i128::from(order.lots) <= 0 {
        return Ok(true);
    }
    let CommandKind::Amend { previous_generation } = command.kind else { return Ok(false) };
    let held = view.orders[side].filter(|old| old.key.id == command.key.id && old.key.generation == previous_generation)
        .ok_or("Unknown: reference amendment has no matching reservation")?;
    let seen = view.own_remaining[side].unwrap_or(held.remaining).min(held.remaining);
    let position = economics.pricing.quantity_atoms(view.inventory)?;
    let reserve = |ticks: i64, lots: u64| {
        crate::control::reward::economic_opening_order_reserve_atoms(
            economics.pricing.contract, position, direction, economics.pricing.quantity_atoms(lots)?,
            ticks.checked_mul(economics.tick_atoms).ok_or("Unknown: reference price overflow")?,
            economics.segment_ns,
        )
    };
    Ok(reserve(order.price_ticks, order.lots)? <= reserve(held.price_ticks, seen)?)
}

/// A touch replenishment can be answered on sending. If rejection
/// restores the identical state, the deterministic reference retries
/// with the same law. Sum that geometric series before advancing time.
fn immediate_replenishment(
    sent: &State, phase: [u8; 2], side: usize, policy: &dyn ReactivePolicy,
    law: &super::market_events::ProductionLaw<'_>, work: &mut dyn SolverWork,
) -> Result<(Option<(State, f64, Interval)>, Interval)> {
    work.charge(2)?;
    let command = sent.pending[side].ok_or("missing replenishment command")?;
    let clock = law.command_law(command.kind)?;
    let [accept, removed, reject] = clock.immediate;
    let order = command.replacement.ok_or("missing replenishment limit")?;
    if removed != 0.0 || reject >= 1.0 || phase[side] != 0
        || !sent.economic_bbo_atoms.is_some_and(|bbo| order.price_ticks.checked_mul(law.tick_atoms) == Some(bbo[side]))
    {
        return Err("Unknown: reactive answer has no finite touch closure".into());
    }
    if reject > 0.0 {
        let mut retry = *sent;
        retry.apply_change([0; 2], Change::Resolve {
            side, command: command.id, effect: joint_fill::Effect::Reject,
        })?;
        Observable::observe(sent, &mut retry, law.tick_atoms);
        let action = policy.react(&Observable::of(&ModelState::normalized(retry, phase)))?;
        let send = Change::Send { side, command };
        if action.as_slice() != [send] { return Err("Unknown: rejection changes replenishment policy".into()); }
        retry.apply_change([0; 2], send)?;
        if retry != *sent { return Err("Unknown: rejection changes replenishment state".into()); }
    }
    let survival = Interval::point(1.0).sub(Interval::point(reject))?;
    let requests = Interval::point(1.0).div_positive(survival)?;
    if accept == 0.0 {
        if clock.phases.is_empty() { return Err("Unknown: replenishment has no exit".into()); }
        return Ok((None, requests));
    }
    let mass = if clock.phases.is_empty() { 1.0 } else { accept / (1.0 - reject) };
    if !(mass > 0.0 && mass <= 1.0) || (mass == 1.0 && !clock.phases.is_empty()) {
        return Err("Unknown: unresolved replenishment survival".into());
    }
    let installation = super::market_events::installation(sent, side, command, law.tick_atoms, None, work)?;
    let [(changes, probability)] = installation.as_slice() else { return Err("uncertain touch installation".into()) };
    if *probability != 1.0 { return Err("invalid touch installation mass".into()); }
    let mut installed = *sent;
    for &change in changes { installed.apply_change([0; 2], change)?; }
    Observable::observe(sent, &mut installed, law.tick_atoms);
    if !policy.react(&Observable::of(&ModelState::normalized(installed, phase)))?.is_empty() {
        return Err("Unknown: replenishment answer triggers another command".into());
    }
    let bounds = if clock.phases.is_empty() { Interval::point(1.0) }
        else { Interval::point(accept).div_positive(survival)?.probability()? };
    Ok((Some((installed, mass, bounds)), requests))
}

/// Apply the wealth-independent part of the mark and the frozen reaction.
#[allow(clippy::too_many_arguments)]
fn physical_successor(
    from: &ModelState,
    mark: &JointMark,
    law: &super::market_events::ProductionLaw<'_>,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    shift: Option<super::joint_fill::PriceShift>,
    work: &mut dyn SolverWork,
) -> Result<impl Iterator<Item = (PhysicalSuccessor, f64, Interval)> + use<>> {
    let mut next = from.core;
    let mut reward = ValueVector::zero();
    let mut maker = Interval::point(0.0);
    let mut cash = Interval::point(0.0);
    let (start_counts, frozen) = from.counts();
    let mut counted = counting.map(|_| start_counts);
    let x_before = x_ticks(&from.core, economics.tick_atoms);
    let mut apply = |next: &mut State, change: Change, reward: &mut ValueVector, counted: &mut Option<[u64; 2]>| -> Result<()> {
        match change {
            Change::EconomicBbo(bbo) => {
                let before = price(next)?;
                next.economic_bbo_atoms = bbo;
                crate::control::reward::economic_quote_change(
                    economics.pricing.contract, economics.pricing.quantity_atoms(next.inventory)?, before, price(next)?,
                )?;
            }
            Change::OfficialMark { exact_atoms } => {
                crate::control::reward::AccountingMark::from_exact_atoms(exact_atoms)?;
                next.official_mark_exact_atoms = Some(exact_atoms);
                next.rounded_mark = true;
            }
            Change::Reduction { side, filled_lots, cost_ticks, .. } => {
                // Priced against X before the position moves.
                let x = price(next)?;
                let prior = next.inventory;
                next.apply_change([0; 2], change)?;
                let (_, net_cash, fee) = economics.pricing.taker_reduction_with_fee(x, side, filled_lots, cost_ticks)?;
                if next.isolated_basis.is_some() && filled_lots > 0 {
                    // A reduce-only execution cannot open a new lot. The
                    // isolated margin pays the fee this execution charged
                    // at its own prices (the one already in `net_cash`),
                    // not a second reserve at the PRICE_FILTER maximum.
                    next.collateral_fill(economics.pricing.contract, prior, 0, fee)?;
                }
                cash = cash.add(net_cash)?;
            }
            change => {
                if matches!(change, Change::Send { .. }) {
                    reward.resources[REQUESTS] = reward.resources[REQUESTS].add(Interval::point(1.0))?;
                }
                let prior = next.inventory;
                if let Some(fill) = next.apply_change([0; 2], change)? {
                    let (_, net_cash) = economics.pricing.maker_execution(price(next)?, fill)?;
                    let contract = economics.pricing.contract;
                    let price_atoms = fill.price_ticks.checked_mul(contract.units().tick)
                        .ok_or("Maker execution price overflow")?;
                    let quantity = economics.pricing.quantity_atoms(fill.lots)?;
                    let amount = contract.notional(price_atoms, quantity)?;
                    let scale = 10_i128.checked_pow(contract.money_decimals.into()).ok_or("money scale overflow")?;
                    maker = maker.add(Interval::from_integer(amount).div_positive(Interval::from_integer(scale))?)?;
                    if next.isolated_basis.is_some() {
                        let contract = economics.pricing.contract;
                        let limit = fill.price_ticks.checked_mul(contract.units().tick).ok_or("fill price overflow")?;
                        let fee = economics.pricing.maker_fee.split_lot(fill.price_ticks)
                            .ok_or("Unknown: isolated fill fee unavailable")?.mul(Interval::from_integer(fill.lots.into()))?;
                        next.collateral_fill(contract, prior, limit, fee)?;
                    }
                    cash = cash.add(net_cash)?;
                    if let (Some(counting), Some(counts)) = (counting, counted.as_mut())
                        && !frozen
                        && let Some(target) = counting.targets[fill.side]
                        && fill.key == target.generation
                    {
                        counts[fill.side] = counts[fill.side].saturating_add(fill.lots).min(target.cap);
                    }
                }
            }
        }
        Ok(())
    };
    for &change in &mark.changes {
        let change = match shift { Some(back) => back.change(change)?, None => change };
        apply(&mut next, change, &mut reward, &mut counted)?;
    }
    let phase = mark.phase.unwrap_or(from.phase);
    next.market = mark.condition;
    let mut installed = None;
    if !mark.cash_exit && mark.observed && !next.liquidation(economics.pricing.contract)? {
        Observable::observe(&from.core, &mut next, economics.tick_atoms);
        let view = Observable::of(&ModelState::normalized(next, phase));
        let reactions = policy.react(&view)?;
        let single = reactions.len() == 1;
        for change in reactions {
            if !matches!(change, Change::Send { .. } | Change::Abandon { .. }) {
                return Err("reference policy may only send or abandon command intents".into());
            }
            if policy.finite_commitment() && !reuses_opening_reserve(&view, change, economics)? {
                continue;
            }
            // Phase zero is conditional on still being unanswered.
            // The cut branches on immediate answers separately. Here a
            // reactive answer could itself trigger another send in the
            // same jump, so assigning its mass to phase zero is invalid.
            if let Change::Send { side, command } = change
                && law.command_law(command.kind)?.immediate.iter().any(|&mass| mass > 0.0)
            {
                if !single || command.kind != joint_fill::CommandKind::Post {
                    return Err("Unknown: reactive send requires a simultaneous answer law".into());
                }
                apply(&mut next, change, &mut reward, &mut counted)?;
                let (answer, requests) = immediate_replenishment(&next, phase, side, policy, law, work)?;
                installed = answer;
                reward.resources[REQUESTS] = requests;
                continue;
            }
            apply(&mut next, change, &mut reward, &mut counted)?;
        }
    }
    if policy.finite_commitment() {
        // Ordinary fills consume the two-sided potential exactly; a
        // transition whose fills plus remaining potential exceed the
        // potential before it opens unbounded exposure.
        let before = from.core.commitment_potential()?;
        let after = next.commitment_potential()?;
        for side in 0..2 {
            let filled = next.fills[side].checked_sub(from.core.fills[side])
                .ok_or("joint event lost execution counts")?;
            if after[side].checked_add(filled).is_none_or(|used| used > before[side]) {
                return Err("Unknown: commitment potential violated".into());
            }
        }
    }
    // Price the combined event once from self-financing cash and the
    // marked inventory on its two cuts. In particular a simultaneous fill
    // and price move uses the closing price for the fill's inventory.
    if from.core.inventory != next.inventory || from.core.economic_bbo_atoms != next.economic_bbo_atoms {
        let inventory_value = |state: &State| -> Result<Interval> {
            if state.inventory == 0 {
                return Ok(Interval::point(0.0));
            }
            price(state)?.ok_or_else(|| "Unknown: joint event inventory lacks its economic BBO".to_string())?
                .inventory_value(economics.pricing.contract, economics.pricing.quantity_atoms(state.inventory)?)
        };
        reward.profit = crate::control::reward::wealth_change(inventory_value(&from.core)?, inventory_value(&next)?, cash)?;
    } else {
        reward.profit = cash;
    }
    let x_after = x_ticks(&next, economics.tick_atoms);
    let x_increment = match (x_before, x_after) {
        (Some(before), Some(after)) => after - before,
        (None, None) => 0.0,
        _ => return Err("Unknown: a mark changes whether X is identified".into()),
    };
    let freezes = counting.is_some_and(|counting| counting.stop == StopRule::FreezeCountAtFirstPrintOrShift && is_public_event(mark));
    let counts = match (counting, counted) {
        (Some(counting), Some(counts)) => [0, 1].map(|side| counting.targets[side].map(|_| {
            counts[side] | if frozen || freezes { COUNT_FROZEN } else { 0 }
        })),
        _ => [None; 2],
    };
    let anchors = identity_anchors(counting);
    let branch = |core, mass, bounds, reward| {
        let next = canonical_generations(core, &anchors);
        let state = PhysicalState::of(&ModelState::normalized_counts(next, phase, counts));
        (PhysicalSuccessor { state, reward, maker, x_increment }, mass, bounds)
    };
    let (pending, bounds) = match installed {
        Some((_, p, b)) => (1.0 - p, Interval::point(1.0).sub(b)?.probability()?),
        None => (1.0, Interval::point(1.0)),
    };
    let answer = installed.map(|(core, p, b)| branch(core, p, b, reward.clone()));
    Ok((pending > 0.0).then(|| branch(next, pending, bounds, reward)).into_iter().chain(answer))
}

fn value_successor(
    from: &ModelState,
    PhysicalSuccessor { state: physical, reward, maker, x_increment }: PhysicalSuccessor,
) -> Result<Successor> {
    let state = ModelState { print_exit: false, resolved_exit: false, core: physical.core, phase: physical.phase, funding_cursor: from.funding_cursor };
    Ok(Successor { state, reward, maker, x_increment })
}

fn unknown(error: &str) -> bool {
    error.starts_with("Unknown")
}

/// The prefix of an error only the tilt response meets (`Counting::
/// tilt_response`): the rows without it may still be built (the fill
/// forecast forms its moments without the response, `forecast::solve`).
pub(crate) const TILT_RESPONSE_ERROR: &str = "tilt response: ";

fn response_error(error: impl std::fmt::Display) -> String {
    format!("{TILT_RESPONSE_ERROR}{error}")
}

/// One row before CSR assembly: its entries by target row (rate, rate·ΔX),
/// the self-loop increment, the tilt response, its reward and components.
#[derive(Clone, Debug)]
struct NodeRow {
    packed: Option<(Arc<Vec<crate::control::value::reward_moments::RewardEdge>>, i64)>,
    liquidation_exit: bool,
    /// Marked cash aggregated per successor as generated (`RewardEdge`).
    reward_marks: BTreeMap<usize, crate::control::value::reward_moments::RewardEdge>,
    cash_flow: Interval,
    entries: BTreeMap<usize, (f64, f64)>,
    self_increment: f64,
    /// The tilt response of the entries, per side: (∂rate, ∂rate·ΔX) by
    /// target, and ∂ of the self-loop increment (a counting extension with
    /// `tilt_response`).
    tilt: Option<Box<TiltRow>>,
    components: ValueVector,
    reward: Interval,
}

impl NodeRow {
    /// One accumulator per distinct successor, including monetary
    /// self-marks. Marks that share a target only add to its moments.
    fn admit_target(&self, source: usize, target: usize, monetary: bool, work: &mut dyn SolverWork) -> Result<()> {
        use crate::control::inventory::reserve_tree_entry;
        use crate::control::value::reward_moments::RewardEdge;
        if monetary && !self.reward_marks.contains_key(&target) {
            reserve_tree_entry(work, &self.reward_marks)?;
            // The packed mark survives the temporary aggregation trees.
            work.reserve_memory(std::mem::size_of::<RewardEdge>())?;
        }
        if target != source && !self.entries.contains_key(&target) {
            reserve_tree_entry(work, &self.entries)?;
            let mut bytes = std::mem::size_of::<(usize, f64)>();
            if !monetary {
                bytes += std::mem::size_of::<(usize, f64)>();
                if let Some(tilt) = self.tilt.as_deref() {
                    reserve_tree_entry(work, &tilt.entries)?;
                    bytes += 4 * std::mem::size_of::<(usize, f64)>();
                }
            }
            work.reserve_memory(bytes)?;
        }
        Ok(())
    }

    /// The scratch trees last for one expansion only. A stencil is
    /// shared iff translation maps its entire marked support bijectively
    /// onto this actual row with identical R,D,S and cash evidence. The
    /// current flow, totals and resource vector remain anchor-specific.
    fn pack(&mut self, index: usize, states: &Representatives, built: &[BuiltRow], work: &mut dyn SolverWork) {
        let here = &states.nodes[index];
        let template = (|| {
            if self.liquidation_exit || here.family == index || self.reward_marks.is_empty() { return None; }
            let base = built.get(here.family)?.as_ref().ok()?;
            let (marks, shift) = base.packed.as_ref()?;
            if base.liquidation_exit || *shift != 0 || marks.len() != self.reward_marks.len() { return None; }
            let offset = here.back.ticks.checked_sub(states.nodes[here.family].back.ticks)?;
            if states.translated_target(here.family, offset)? != index { return None; }
            for mark in marks.iter() {
                let target = states.translated_target(mark.target, offset)?;
                let actual = self.reward_marks.get(&target)?;
                if actual.rate != mark.rate || actual.rate_bounds != mark.rate_bounds || actual.first != mark.first
                    || actual.second != mark.second || actual.maker != mark.maker || actual.common_cash != mark.common_cash {
                    return None;
                }
            }
            Some((Arc::clone(marks), offset))
        })();
        let scratch = crate::control::inventory::btree_heap(&self.entries)
            .saturating_add(crate::control::inventory::btree_heap(&self.reward_marks));
        self.entries = BTreeMap::new();
        let marks = std::mem::take(&mut self.reward_marks);
        self.packed = Some(template.unwrap_or_else(|| (Arc::new(marks.into_values().collect()), 0)));
        work.release_scratch(scratch);
    }

    fn take_marks(&mut self, states: &Representatives)
        -> Result<Vec<crate::control::value::reward_moments::RewardEdge>>
    {
        let Some((shared, offset)) = self.packed.take() else { return Ok(Vec::new()) };
        let mut marks = Arc::unwrap_or_clone(shared);
        if offset != 0 {
            for mark in &mut marks {
                mark.target = states.translated_target(mark.target, offset)
                    .ok_or("registered price stencil lost a successor")?;
            }
            marks.sort_unstable_by_key(|mark| mark.target);
        }
        Ok(marks)
    }

    fn empty() -> Self {
        Self {
            packed: None,
            liquidation_exit: false,
            reward_marks: BTreeMap::new(),
            cash_flow: Interval::point(0.0),
            entries: BTreeMap::new(),
            self_increment: 0.0,
            tilt: None,
            components: ValueVector::zero(),
            reward: Interval::point(0.0),
        }
    }
}

/// The tilt response of one row (`NodeRow::tilt`).
#[derive(Clone, Debug, Default)]
struct TiltRow {
    entries: BTreeMap<usize, [(f64, f64); 2]>,
    self_increment: [f64; 2],
}

/// The row of one canonical state: every predicted event and joint mark at
/// it, applied in real order with the reaction on observed events, each
/// successor its own row (admitted when first reached).
#[allow(clippy::too_many_arguments)]
fn node_row(
    representatives: &mut Representatives,
    index: usize,
    state: &ModelState,
    law: &super::market_events::ProductionLaw<'_>,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    work: &mut dyn SolverWork,
    prediction: &mut Option<(PhysicalState, Prediction)>,
    scratch: &mut crate::control::forecast::TiltScratch,
    final_slot: &mut bool,
    retain_rewards: bool,
    projected_ns: Option<u64>,
    compress_redraw: bool,
) -> Result<NodeRow> {
    let mut row = NodeRow::empty();
    if counting.is_none() && retain_rewards && policy.wealth_is_final(&state.core) {
        return Ok(row);
    }
    if state.core.liquidation(economics.pricing.contract)? {
        if !retain_rewards {
            return Err("Unknown: liquidation stops the ordinary fill law".into());
        }
        // First entry into liquidation is an exit from the ordinary law.
        // Its incoming rate and cash stay on the predecessor. The venue
        // settlement certificate is evaluated by boundary_certificates.
        row.liquidation_exit = true;
        return Ok(row);
    }
    // The law reads the physical state alone (the Funding cursor moves
    // only at calendar boundaries): one prediction serves every cursor.
    let physical = PhysicalState::of(state);
    let race = if retain_rewards && counting.is_none() && law.censored_post(state, work)? {
        Some(law.opening_race(state, work, projected_ns, compress_redraw)?)
    } else { None };
    let predicted = if let Some((known, rate)) = &race {
        if !rate.is_finite() || *rate < 0.0 { return Err("Unknown: invalid censored packet rate".into()); }
        if *rate > 0.0 {
            use crate::control::value::reward_moments::RewardEdge;
            let target = representatives.register(&ModelState { print_exit: true, ..*state }, Some((work, true)))?;
            row.admit_target(index, target, true, work)?;
            // The continuation includes the entire unknown jump (including
            // possible execution). Its cash must not also be charged here.
            let mut edge = RewardEdge::new(target);
            edge.absorb(*rate, Interval::point(0.0))?;
            row.reward_marks.insert(target, edge);
            row.entries.insert(target, (*rate, 0.0));
        }
        known
    } else {
        if prediction.as_ref().is_none_or(|(key, _)| *key != physical) {
            *prediction = None;
            let row = law.predict(&physical.prediction_state(), economics.pricing.contract, work)?;
            *prediction = Some((physical, row));
        }
        &prediction.as_ref().ok_or("missing physical prediction")?.1
    };
    let events = &predicted.events;
    {
        // The running capital time of the state's actual orders and its
        // continuous cash flow.
        if let Some(mark) = margin_mark_atoms(&state.core)? {
            let hold = economics.pricing.hold(&state.core, mark, Interval::point(1.0), economics.segment_ns)?;
            row.components.resources[CAPITAL_SECONDS] = row.components.resources[CAPITAL_SECONDS]
                .add(hold.resources[CAPITAL_SECONDS])?;
            row.reward = row.reward.add(hold.profit)?;
            row.cash_flow = hold.profit;
        } else if state.core.inventory != 0 || !state.core.settled() {
            return Err("Unknown: a state with exposure has no Official Mark for its capital".into());
        }
    }
    let respond = counting.is_some_and(|counting| counting.tilt_response);
    if respond {
        // The statistic is counted in the tick the law tilted with.
        if law.tick_atoms != economics.tick_atoms {
            return Err(response_error("the law's fill price tilt is in another tick"));
        }
        scratch.admit(events.iter().map(|event| event.marks.len()).max().unwrap_or(0), work)?;
        row.tilt = Some(Box::default());
    }
    // The caller owns recovery. A refused mark invalidates this whole
    // row, including its partial CSR, resource totals and cash moments.
    for (position, event) in events.iter().enumerate() {
        let rate = predicted.hawkes.as_ref().and_then(|(first, rates)|
            rates.get(position.checked_sub(*first)?)).copied().unwrap_or(event.rate);
        work.charge(event.marks.len().saturating_add(1))?;
        if !(rate.is_finite() && rate >= 0.0) {
            return Err("invalid predicted event rate".into());
        }
        let mass: f64 = event.marks.iter().map(|mark| mark.probability).sum();
        if event.marks.iter().any(|mark| !(0.0..=1.0).contains(&mark.probability))
            || (mass - 1.0).abs() > 64.0 * f64::EPSILON * event.marks.len().max(1) as f64
        {
            return Err("predicted joint marks are not one normalized law".into());
        }
        if respond {
            // ∂p_θ(m)/∂θ_s of the event's (already tilted) marks: the same
            // grouping and statistic the tilt applies.
            crate::control::forecast::tilt_slopes(state, &event.marks, economics.tick_atoms, predicted.shift, scratch).map_err(response_error)?;
        }
        for (position, mark) in event.marks.iter().enumerate() {
            if rate == 0.0 || mark.probability == 0.0 {
                continue;
            }
            let flux = rate * mark.probability;
            if flux == 0.0 {
                return Err("Unknown: positive joint mark intensity underflows".into());
            }
            work.charge(mark.changes.len().saturating_add(1))?;
            for (physical, mass, bounds) in physical_successor(state, mark, law, policy, economics, counting, predicted.shift, work)? {
                let flux = flux * mass;
                if flux == 0.0 { return Err("Unknown: replenishment intensity underflows".into()); }
                let mut successor = value_successor(state, physical)?;
                successor.reward.validate()?;
                let scored = successor.reward.profit;
                // The disposal's continuation renames the reached state; the
                // terminal test reads the state as the mark left it.
                let actual_target = successor.state;
                if mark.cash_exit {
                    if !retain_rewards || counting.is_some() || !(projected_ns.is_some() || compress_redraw) {
                        return Err("marked exit outside opening valuation".into());
                    }
                    successor.state.print_exit = true;
                    successor.state.resolved_exit = true;
                    // The future commitment envelope is independent of
                    // queue coordinates. Never reuse a representative depth.
                    successor.state.core.touch_lots = [None; 2];
                    successor.state.core.ahead_bound = [None; 2];
                    for order in successor.state.core.orders.iter_mut().flatten() { order.ahead = 0; }
                } else if counting.is_none() {
                    successor.state = policy.continuation_state(successor.state);
                }
                let stopped = counting.filter(|counting| counting.stop == StopRule::FirstPrintOrShift && is_public_event(mark));
                // Only the pre-admitted final slot needs a separate lookup.
                // Normal successors factor and probe the family just once.
                let existing = if *final_slot && retain_rewards && policy.wealth_is_final(&actual_target.core) {
                    representatives.index(&successor.state)
                } else { None };
                let target = match (stopped, existing) {
                    (Some(counting), _) => stopped_index(successor.state.counts().0, &counting)?,
                    (None, Some(index)) => index,
                    (None, None) if *final_slot && retain_rewards
                        && policy.wealth_is_final(&actual_target.core)
                        && policy.wealth_is_final(&successor.state.core) => {
                        *final_slot = false;
                        representatives.register(&successor.state, None)?
                    }
                    (None, None) => {
                        match representatives.register(&successor.state, Some((work, true))) {
                            Ok(target) => target,
                            Err(error) => return Err(error),
                        }
                    }
                };
                row.admit_target(index, target, retain_rewards, work)?;
                let weight = Interval::point(rate).scale(mark.probability)?;
                let weight = if mass == 1.0 { weight } else { weight.mul(bounds)? };
                if retain_rewards {
                    use crate::control::value::reward_moments::RewardEdge;
                    let edge = row.reward_marks.entry(target).or_insert_with(|| RewardEdge::new(target));
                    edge.absorb_weighted(flux, weight, successor.reward.profit)?;
                    if successor.maker.lower < 0.0 { return Err("negative Maker notional".into()); }
                    edge.maker = edge.maker.add(successor.maker.mul(weight)?.max(Interval::point(0.0)))?;
                }
                row.reward = row.reward.add(scored.mul(weight)?)?;
                row.components = row.components.add(&successor.reward.scale(weight)?)?;
                if target == index {
                    row.self_increment += flux * successor.x_increment;
                } else {
                    let entry = row.entries.entry(target).or_insert((0.0, 0.0));
                    entry.0 += flux;
                    entry.1 += flux * successor.x_increment;
                }
                if let Some(tilt) = row.tilt.as_deref_mut() {
                    let slope = scratch.slopes[position];
                    for side in 0..2 {
                        let response = rate * slope[side] * mass;
                        if target == index {
                            tilt.self_increment[side] += response * successor.x_increment;
                        } else {
                            let entry = &mut tilt.entries.entry(target).or_default()[side];
                            entry.0 += response;
                            entry.1 += response * successor.x_increment;
                        }
                    }
                }
            }
        }
    }
    Ok(row)
}

/// Build the rows (§4.2) of the canonical generator: the exposure rows and
/// every canonical state reached from them, each built once from its own
/// events, until no new state is reached or the resources stop. Rows the
/// resources leave unexpanded are `RowStatus::Unbuilt` (their values and
/// every value depending on them Unknown); a row whose law or successor
/// cannot be read is `Missing`. A counting extension with a stopping rule
/// appends one absorbing row per counted value a stopping mark reaches
/// (`JointRows::stopped`).
pub(crate) fn build_rows(
    representatives: &mut Representatives,
    law: &super::market_events::ProductionLaw<'_>,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    work: &mut dyn SolverWork,
) -> Result<JointRows> {
    let mut rows = RowAssembly::default();
    rows.expand(representatives, law, policy, economics, counting, None, work)?;
    rows.finish(representatives, policy, work)
}

/// Build cash moments from the same marked production law on physical rows.
/// The cut funds the initial plan. A frozen reaction may retire inventory
/// or reuse a working reservation, never assume a new wallet deposit.
pub(crate) fn build_reward_rows(
    representatives: &mut Representatives,
    law: &super::market_events::ProductionLaw<'_>,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    horizon_ns: u64,
    local_floor: Option<usize>,
    boundary_width: BoundaryWidth<'_>,
    work: &mut dyn SolverWork,
) -> Result<JointRows> {
    let mut rows = RowAssembly::default();
    rows.local_floor = local_floor;
    rows.expand_reward(representatives, law, policy, economics, horizon_ns, None, &[], boundary_width, work)?;
    rows.finish(representatives, policy, work)
}

/// Utility width and sensitivities to the two incoming cash moments.
/// Used only for work ordering, never as a truncation certificate.
pub(crate) type BoundaryWidth<'a> = &'a mut dyn FnMut(&ModelState, &mut dyn SolverWork) -> Result<[f64;3]>;

#[derive(Clone, Copy)]
struct Frontier {
    // Unnormalized forward mass and cash moments at first discovery.
    p: f64, first: f64, second: f64,
    width: [f64;3], cost: f64,
    seed_successor: bool,
}

impl Frontier {
    fn key(self, index: usize) -> (u8, u64, std::cmp::Reverse<usize>) {
        let score = (self.p * self.width[0] + self.first.abs() * self.width[1]
            + self.second.abs() * self.width[2]) / self.cost;
        let priority = if score.is_finite() { score.max(0.0) } else { f64::INFINITY };
        // Uncertified exits come first. In a rolling graph use the
        // first-layer reservation for actual seed successors before
        // expanding grandchildren, then rank by marginal error / cost.
        let tier = if priority.is_infinite() { 2 } else { u8::from(self.seed_successor) };
        (tier, priority.to_bits(), std::cmp::Reverse(index))
    }
}

// Unexpanded frontier slots carry no accumulator, economic vector or trees.
type BuiltRow = std::result::Result<Box<NodeRow>, RowStatus>;

/// The immediate predecessor only. No dependency on old row numbers,
/// reach mass, value, wealth, terminal cut or permission to send.
pub(crate) struct PriorRows {
    pub carry: Option<crate::control::publication::Carry>,
    pub identity: String,
    pub representatives: Arc<Representatives>,
    pub rows: Arc<JointRows>,
}

impl PriorRows {
    fn restore(&self, from: &ModelState, index: usize, current: &mut Representatives,
        work: &mut dyn SolverWork,
    ) -> Result<Option<NodeRow>> {
        let Some(i) = self.representatives.index(from) else { return Ok(None) };
        if self.rows.status[i] != RowStatus::Built || self.representatives.nodes[i].state() != *from {
            return Ok(None);
        }
        let prior = &self.rows.reward_rows()?[i];
        if prior.marks.is_empty() { return Ok(None); }
        work.charge(prior.marks.len().saturating_add(1))?;
        let mut row = NodeRow::empty();
        row.components = self.rows.components[i].clone();
        row.reward = self.rows.reward[i];
        row.cash_flow = prior.flow;
        for mut edge in prior.marks.iter().copied() {
            let state = self.representatives.nodes[edge.target].state();
            let j = current.register(&state, Some((work, true)))?;
            row.admit_target(index, j, true, work)?;
            edge.target = j;
            // The ordinary operator never consumes the X/tilt blocks.
            if j != index { row.entries.insert(j, (edge.rate, 0.0)); }
            if row.reward_marks.insert(j, edge).is_some() {
                return Err("non-injective monetary successor remap".into());
            }
        }
        Ok(Some(row))
    }
}

/// Why the ordinary graph stopped expanding, independently of whether
/// the remaining rows later received boundary certificates.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ExpansionStop {
    Frontier,
    ProjectedWork,
    ProjectedTime,
    ProjectedMemory,
    RefusedWork,
    RefusedMemory,
}

impl From<crate::control::inventory::ResourceRefusal> for ExpansionStop {
    fn from(reason: crate::control::inventory::ResourceRefusal) -> Self {
        use crate::control::inventory::ResourceRefusal;
        match reason {
            ResourceRefusal::Memory => Self::RefusedMemory,
            ResourceRefusal::Work => Self::RefusedWork,
        }
    }
}

/// One frozen policy on an append-only representation. Canonical row
/// numbers never change, so new Funding cursors and other policies only
/// extend the suffix. Pack CSR once after closure or interruption.
#[derive(Default)]
pub(crate) struct RowAssembly {
    pub(crate) stop: Option<ExpansionStop>,
    pub(crate) prior_rows: Option<Arc<PriorRows>>,
    pub(crate) reused: usize,
    built: Vec<BuiltRow>,
    counting: Option<Counting>,
    retain_rewards: bool,
    fastest: f64,
    edges: usize,
    final_slot: bool,
    interrupted: bool,
    pub(crate) first_frontier: bool,
    pub(crate) integrate_depth: bool,
    pub(crate) local_floor: Option<usize>,
    pub(crate) priced_floor: usize,
    pub(crate) shared_horizon_ns: Option<u64>,
    pub(crate) widened: bool,
    pub(crate) resolution: Option<f64>,
}

impl RowAssembly {
    fn admit_rows(rows: &mut Vec<BuiltRow>, count: usize, finishing: bool, work: &mut dyn SolverWork) -> Result<()> {
        if count <= rows.capacity() { return Ok(()); }
        let target = if finishing { count } else { count.max(rows.capacity().saturating_mul(2)) };
        crate::control::inventory::grow_buffer_inner(work, rows, target, "generator row allocation", finishing)
    }

    pub(crate) fn interrupted(&self) -> bool {
        self.interrupted
    }

    pub(crate) fn covers(&self, count: usize) -> bool {
        self.built.len() == count
    }

    pub(crate) fn expand_reward(
        &mut self, representatives: &mut Representatives, law: &super::market_events::ProductionLaw<'_>,
        policy: &dyn ReactivePolicy, economics: &RowEconomics<'_>, horizon_ns: u64,
        disposal_horizon_ns: Option<u64>, support_ends: &[usize],
        boundary_width: BoundaryWidth<'_>, work: &mut dyn SolverWork,
    ) -> Result<()> {
        self.expand(representatives, law, policy, economics, None,
            Some((horizon_ns, disposal_horizon_ns, support_ends, boundary_width)), work)
    }

    fn expand(
        &mut self,
        representatives: &mut Representatives,
        law: &super::market_events::ProductionLaw<'_>,
        policy: &dyn ReactivePolicy,
        economics: &RowEconomics<'_>,
        counting: Option<Counting>,
        reward: Option<(u64, Option<u64>, &[usize], BoundaryWidth<'_>)>,
        work: &mut dyn SolverWork,
    ) -> Result<()> {
        let retain_rewards = reward.is_some();
        let horizon = reward.as_ref().map_or(0, |(ns, _, _, _)| *ns) as f64 / 1e9;
        let disposal_horizon = reward.as_ref().and_then(|(_, ns, _, _)| *ns).map(|ns| ns as f64 / 1e9);
        let support_ends: &[usize] = reward.as_ref().map_or(&[], |(_, _, ends, _)| *ends);
        let mut boundary_width = reward.map(|(_, _, _, width)| width);
        let first = self.built.len();
        let seeds = representatives.nodes.len();
        if first != 0 && first == seeds {
            return Ok(());
        }
        let added_seeds = seeds.checked_sub(first).ok_or("generator representation shrank")?;
        if first == 0 && representatives.nodes.iter().all(|node| node.exposure == 0.0) {
            return Err("generator build needs conditional exposure points".into());
        }
        if counting.is_none() && representatives.nodes[first..].iter().any(|node| node.exposure > 0.0 && node.counts() != [0; 2]) {
            return Err("generator exposure carries cumulative fills without a counting extension".into());
        }
        if representatives.anchors != identity_anchors(counting) {
            return Err("generator rows are built with the anchors of their representation".into());
        }
        self.counting = counting;
        self.retain_rewards = retain_rewards;
        reserve_solver_items::<usize>(work, added_seeds)?;
        Self::admit_rows(&mut self.built, seeds, false, work)?;
        let mut order: Vec<_> = (first..seeds).collect();
        // Ordinary exposure rows already form contiguous groups in first
        // use order (Keep, compatible previous plan, then domain order).
        // Do not interleave rare branches of one action with the likely
        // branches of another. Outside those groups keep weight priority.
        // All later seeds were appended by a different policy or Funding.
        // The original action partition has already been consumed.
        let support_ends = if first == 0 { support_ends } else { &[] };
        let grouped = support_ends.last().copied().unwrap_or(0);
        if grouped > seeds || support_ends.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("invalid generator support partition".into());
        }
        if counting.is_none() {
            order[grouped..].sort_unstable_by(|&a, &b| {
                representatives.nodes[b].exposure.total_cmp(&representatives.nodes[a].exposure)
                    .then_with(|| a.cmp(&b))
            });
        }
        let mut group = 0;
        let built = &mut self.built;
        built.resize_with(seeds, || Err(RowStatus::Unbuilt));
        let mut prediction = None;
        let mut scratch = crate::control::forecast::TiltScratch::default();
        let mut final_slot = self.final_slot;
        if first == 0 && counting.is_none() && retain_rewards {
            let refused = work.refusals();
            match Representatives::reserve_final_destination(work) {
                Ok(()) => final_slot = true,
                Err(_) if work.refused_since(refused) => work.recovered(),
                Err(error) => return Err(error),
            }
        }
        // Work for the reverse graph, SCC bounds, sparse propagation and
        // publication must still fit after each expansion. Measure the cost
        // of the actual rows here, not a machine-specific state limit.
        let initial_bytes = work.held_bytes();
        let mut fastest = self.fastest;
        let mut edges = self.edges;
        // An absorbing Keep needs no prediction and consumes no event
        // work. Its elapsed setup time cannot estimate the cost of a
        // Post row. Start extrapolating after the first nonterminal
        // support has had a chance to pass actual resource admission.
        self.stop = None;
        let mut priced_rows = 0usize;
        let mut sampling_start = std::time::Instant::now();
        let mut sampling_work = work.remaining();
        let mut next = 0;
        type Priority = (u8, u64, std::cmp::Reverse<usize>);
        let mut priority = std::collections::BTreeSet::<Priority>::new();
        let mut priority_bytes = 0u64;
        // Per state: reach mass, own boundary width ΔV (negative: not yet
        // certified), and the estimated cost ĉ of building its row.
        let mut reach = Vec::<Frontier>::new();
        if retain_rewards {
            crate::control::inventory::grow_buffer(work, &mut reach, added_seeds, "generator frontier")?;
            reach.extend(representatives.nodes[first..].iter().map(|node| Frontier { seed_successor: false, p: node.exposure, first: 0.0, second: 0.0, width: [0.0;3], cost: 1.0 }));
        }
        let mut local_floor = self.local_floor;
        let mut frontier_size = added_seeds.max(1);
        while first + next < representatives.nodes.len() {
            // First price the command chain, not the Cartesian product
            // of public depth redraws. All physical exits still need a
            // certificate. A compatible refinement can revisit those exits.
            if next == added_seeds && disposal_horizon.is_some() {
                if self.first_frontier {
                    frontier_size = added_seeds.max(1);
                } else {
                    frontier_size = (representatives.nodes.len() - first).max(1);
                }
                local_floor = local_floor.map(|min| min.max(frontier_size));
            }
            if self.first_frontier && next >= frontier_size.max(self.priced_floor)
                && priority.last().is_none_or(|&(tier, _, _)| tier == 0)
            {
                self.stop = Some(ExpansionStop::Frontier);
                break;
            }
            // Expand every seed, then stop at the first frontier for which
            // every remaining branch has a finite certificate estimate.
            // The publication pass must independently recertify each exit.
            if retain_rewards && next >= added_seeds
                && local_floor.is_some_and(|minimum| next >= minimum.max(self.priced_floor))
                && priority.last().is_some_and(|&(tier, key, std::cmp::Reverse(index))| tier < 2
                    && self.resolution.is_none_or(|budget| tier == 0
                        // Work cost orders the frontier. It does not
                        // divide the cash uncertainty of stopping here.
                        && f64::from_bits(key) * reach[index - first].cost
                            <= budget / frontier_size as f64))
            {
                self.stop = Some(ExpansionStop::Frontier);
                break;
            }
            if retain_rewards && priced_rows > 0 {
                let size = representatives.nodes.len();
                let sparse = size.saturating_add(edges);
                let certification = sparse.saturating_mul(2).saturating_mul(2);
                // One sparse advance and at least one dense accumulation
                // per Poisson step. The actual tail proof and memory
                // reservations remain mandatory after this cost estimate.
                let propagation_time = self.shared_horizon_ns.map_or(horizon, |ns| ns as f64 / 1e9);
                let steps = (fastest * propagation_time).ceil() as usize;
                let propagation = sparse.saturating_add(size).saturating_mul(steps.max(1));
                let publication = size.saturating_mul(2);
                let finish = certification.saturating_add(propagation).saturating_add(publication);
                let spent = sampling_work.saturating_sub(work.remaining());
                let next_row = spent.div_ceil(priced_rows).max(1);
                // A rolling terminal reads one certificate per built row.
                // It never constructs a second disposal generator.
                let disposal = if self.shared_horizon_ns.is_some() { next } else { disposal_horizon.map_or(0, |duration| {
                    let steps = ((fastest * duration).ceil() as usize).max(1);
                    next_row.saturating_mul(size)
                        .saturating_add(certification)
                        .saturating_add(sparse.saturating_add(size).saturating_mul(steps))
                }) };
                // Project the outstanding rows of the *whole* next support,
                // not just its most likely branch. The estimate only orders
                // work. Each row still faces real resource admission and any
                // interruption still needs the usual boundary certificate.
                while support_ends.get(group).is_some_and(|&end| end <= next) {
                    group += 1;
                }
                let pending = support_ends.get(group).map_or(1, |end| *end - next);
                let required = finish.saturating_add(next_row.saturating_mul(pending)).saturating_add(disposal);
                // Memory, like time, must remain for what follows the rows:
                // the reverse graph, certificates, the disposal rows and
                // the propagation vectors are all sized by the rows and
                // edges built here. Expansion stops while the host's
                // measured unreserved headroom still holds as much again as
                // these rows were admitted. The projection only orders
                // work; every later buffer still faces real admission, and
                // a refusal there is Unknown, never an overrun.
                let expansion_bytes = work.held_bytes().saturating_sub(initial_bytes);
                self.stop = if work.remaining() <= required {
                    Some(ExpansionStop::ProjectedWork)
                } else if work.time_left().is_some_and(|left| {
                    let elapsed = sampling_start.elapsed().as_nanos();
                    spent > 0 && left.as_nanos() <= elapsed.saturating_mul(required as u128) / spent as u128
                }) {
                    Some(ExpansionStop::ProjectedTime)
                } else if work.memory_left().is_some_and(|left| left <= expansion_bytes) {
                    Some(ExpansionStop::ProjectedMemory)
                } else {
                    None
                };
                if self.stop.is_some() { break; }
            }
            let index = if let Some(&seed) = order.get(next) {
                seed
            } else if retain_rewards {
                let Some((_, _, std::cmp::Reverse(index))) = priority.pop_last() else { break };
                index
            } else { next };
            let refused = work.refusals();
            if !retain_rewards { Self::admit_rows(built, index + 1, false, work)?; }
            if let Err(reason) = work.reserve_memory(std::mem::size_of::<NodeRow>()) {
                if retain_rewards && work.refused_since(refused) {
                    self.stop = work.refusals().since(refused).map(ExpansionStop::from);
                    work.recovered();
                    break;
                }
                return Err(reason);
            }
            let state = representatives.nodes[index].state();
            if state.print_exit {
                work.release_scratch(size_of::<NodeRow>() as u64);
                if !retain_rewards || counting.is_some() { return Err("stopped print in point prediction".into()); }
                built[index] = Err(RowStatus::StoppedPrint);
                reach[index - first].p = -1.0;
                next += 1;
                continue;
            }
            let sample = retain_rewards && !policy.wealth_is_final(&state.core);
            if sample && priced_rows == 0 {
                sampling_start = std::time::Instant::now();
                sampling_work = work.remaining();
            }
            // A projected row cannot seed an explicit refinement, or
            // vice versa. All other physical rows remain reusable.
            let eligible = retain_rewards && counting.is_none() && law.silent_depth(&state);
            let restored = match &self.prior_rows {
                Some(cache) if retain_rewards && counting.is_none() && !eligible =>
                    cache.restore(&state, index, representatives, work),
                _ => Ok(None),
            };
            let result = match restored {
                Ok(Some(row)) => { self.reused += 1; Ok(row) }
                Ok(None) => node_row(representatives, index, &state, law, policy, economics, counting, work, &mut prediction, &mut scratch, &mut final_slot, retain_rewards, self.shared_horizon_ns.filter(|_| eligible && self.integrate_depth), eligible && self.first_frontier && !self.widened),
                Err(error) => Err(error),
            };
            if result.is_err() { work.release_scratch(size_of::<NodeRow>() as u64); }
            let row = match result {
                Ok(row) => Ok(row),
                Err(error) if work.refused_since(refused) => {
                    if !retain_rewards { return Err(error); }
                    self.stop = work.refusals().since(refused).map(ExpansionStop::from);
                    work.recovered();
                    break;
                }
                Err(error) if unknown(&error) => {
                    // Preserve the state that actually failed. A Post
                    // awaiting installation and its first working row
                    // depend on different parts of the execution law.
                    let c = &state.core;
                    let reason = format!("{error} [leaf={} q={} pending={:?} phase={:?} working={:?} unreported={:?}]",
                        c.market, c.inventory, c.pending.map(|p| p.map(|p| shape(p.kind))),
                        state.phase, c.orders.map(|o| o.is_some()), c.unreported.map(|u| u.is_some()));
                    if let Err(failure) = work.reserve_memory(reason.capacity()) {
                        if !retain_rewards || !work.refused_since(refused) { return Err(failure); }
                        self.stop = work.refusals().since(refused).map(ExpansionStop::from);
                        work.recovered();
                        break;
                    }
                    Err(RowStatus::Missing(reason))
                }
                Err(error) => return Err(error),
            };
            if sample && row.as_ref().is_ok_and(|row| !row.liquidation_exit) {
                priced_rows += 1;
            }
            // Once node_row succeeds, all departures and their cash are
            // known. A refusal while ranking the successors must stop
            // exploration without discarding this completed source row.
            let scheduled = (|| -> Result<()> {
                if !retain_rewards { return Ok(()); }
                let added = representatives.nodes.len() - first - reach.len();
                if added > 0 {
                    Self::admit_rows(built, representatives.nodes.len(), false, work)?;
                    let count = representatives.nodes.len() - first;
                    if count > reach.capacity() {
                        let target = count.max(reach.capacity().saturating_mul(2));
                        crate::control::inventory::grow_buffer(work, &mut reach, target, "generator frontier")?;
                    }
                    reach.resize(representatives.nodes.len() - first, Frontier { seed_successor: false, p: 0.0, first: 0.0, second: 0.0, width: [-1.0;3], cost: 1.0 });
                    built.resize_with(representatives.nodes.len(), || Err(RowStatus::Unbuilt));
                }
                let incoming = reach[index - first];
                reach[index - first].p = -1.0;
                if let Ok(source) = &row {
                    edges = edges.saturating_add(source.reward_marks.len());
                    // Only physical departures enter L. Reward-only events
                    // still contribute to sparse work and both cash moments.
                    let total: f64 = source.entries.values().map(|entry| entry.0).sum();
                    fastest = fastest.max(total);
                    let arrival = -(-total * horizon).exp_m1();
                    // Final plan §5.2: Priority = h·ΔV/ĉ. h is the reach mass
                    // (a first-arrival heuristic, not a certified first-exit
                    // probability: it orders work and proves nothing), ΔV the
                    // state's own boundary certificate width, ĉ the nonzeros
                    // of the row that discovered it plus one.
                    let cost = (source.entries.len() + 1) as f64;
                    // Conditional holding time before a departure in the
                    // scheduling window, including reward-only self marks.
                    let hold = if total > 0.0 && arrival > 0.0 {
                        (1.0 / total - horizon * (1.0 - arrival) / arrival).clamp(0.0, horizon)
                    } else { 0.0 };
                    let own = source.reward_marks.get(&index);
                    let drift = hold * (source.cash_flow.midpoint() + own.map_or(0.0, |m| m.first.midpoint()));
                    let variance = hold * own.map_or(0.0, |m| m.second.midpoint());
                    let p = incoming.p;
                    let u = incoming.first + p * drift;
                    let v = incoming.second + 2.0 * incoming.first * drift + p * (drift * drift + variance);
                    for (&target, &(rate, _)) in &source.entries {
                        if target < seeds || reach[target - first].p < 0.0 || !(total > 0.0) { continue; }
                        if reach[target - first].width[0] < 0.0 {
                            // A settled successor already has its exact terminal
                            // row. Preserve the incoming cash and arrival time,
                            // without asking for a frontier bound or scheduling it.
                            if counting.is_none() && policy.wealth_is_final(&representatives.nodes[target].state().core) {
                                reach[target - first].p = -1.0;
                                // finish recognizes the certified empty terminal.
                                continue;
                            }
                            let successor = representatives.nodes[target].state();
                            if successor.print_exit {
                                built[target] = Err(RowStatus::StoppedPrint);
                                reach[target - first].p = -1.0;
                                continue;
                            }
                            let width = match boundary_width.as_mut() {
                                Some(width) => width(&representatives.nodes[target].state(), work)?,
                                None => [f64::INFINITY, 0.0, 0.0],
                            };
                            if width.iter().any(|w| !(*w >= 0.0)) { return Err("boundary width is not a width".into()); }
                            // Stop at the first move outside observed
                            // queue depth. Leave this row Unbuilt, with
                            // all its incoming transitions intact. Each
                            // calendar piece must recertify the suffix.
                            if local_floor.is_some() && width[0].is_finite()
                                && (law.beyond_depth_support(&successor) || law.sparse_frontier(&successor, work)?)
                            {
                                reach[target - first].p = -1.0;
                                continue;
                            }
                            // On breadth growth retain the preceding
                            // certified stopping set. Current action seeds
                            // are always expanded, even at an old exit.
                            let old = if self.widened {
                                self.prior_rows.as_ref().and_then(|prior| {
                                    let state = representatives.nodes[target].state();
                                    let i = prior.representatives.index(&state)?;
                                    (prior.representatives.nodes[i].state() == state).then_some(&prior.rows.status[i])
                                })
                            } else { None };
                            if !self.first_frontier && matches!(old, Some(RowStatus::Unbuilt)) && width[0].is_finite() {
                                reach[target - first].p = -1.0;
                                continue;
                            }
                            reach[target - first].seed_successor = matches!(old, Some(RowStatus::Built))
                                || (!self.first_frontier && next < added_seeds && local_floor.is_some() && disposal_horizon.is_some());
                            reach[target - first].width = width;
                            reach[target - first].cost = cost;
                        } else {
                            priority.remove(&reach[target - first].key(target));
                        }
                        if self.integrate_depth && eligible {
                            // Every silent successor still has a marked public
                            // race, including later phases with nonzero early
                            // acceptance. Only a public exit ends this chain.
                            reach[target - first].seed_successor |=
                                law.silent_depth(&representatives.nodes[target].state());
                        } else if self.first_frontier && (next < added_seeds || incoming.seed_successor)
                            && state.core.pending.iter().any(Option::is_some)
                        {
                            let to = representatives.nodes[target].state();
                            // Follow resolution of both commands, including
                            // phases with no earlier chance of application.
                            // Once application has positive rate, later
                            // ages compete on error/cost with other public
                            // successors. Their clocks remain in the row.
                            let answer = state.core.pending != to.core.pending;
                            let before_application = (0..2).any(|side| {
                                state.phase[side] != to.phase[side]
                                    && state.core.pending[side].is_some_and(|cmd|
                                        law.command_law(cmd.kind).ok()
                                            .and_then(|l| l.phases.get(usize::from(state.phase[side])))
                                            .is_some_and(|p| p.answer[0] == 0.))
                            });
                            reach[target - first].seed_successor |= answer || before_application;
                        }
                        // Adjoint of the marked backward operator. The
                        // first/second rates already include mark intensity.
                        let edge = source.reward_marks.get(&target);
                        let d = edge.map_or(0.0, |m| m.first.midpoint());
                        let s = edge.map_or(0.0, |m| m.second.midpoint());
                        let factor = arrival / total;
                        let next_reach = &mut reach[target - first];
                        next_reach.p += factor * p * rate;
                        next_reach.first += factor * (u * rate + p * d);
                        next_reach.second += factor * (v * rate + 2.0 * u * d + p * s);
                        reach[target - first].cost = reach[target - first].cost.min(cost);
                        let bytes = crate::control::inventory::tree_bytes::<Priority, ()>(priority.len() + 1);
                        if bytes > priority_bytes {
                            work.reserve((bytes - priority_bytes) as usize)?;
                            priority_bytes = bytes;
                        }
                        priority.insert(reach[target - first].key(target));
                    }
                }
                Ok(())
            })();
            if let Err(error) = scheduled {
                let Some(reason) = work.refusals().since(refused) else { return Err(error) };
                self.stop = Some(ExpansionStop::from(reason));
                work.recovered();
            }
            let row = row.map(|mut completed| {
                if retain_rewards {
                    completed.pack(index, representatives, built, work);
                }
                Box::new(completed)
            });
            if index < built.len() {
                built[index] = row;
            } else {
                built.push(row);
            }
            if self.stop.is_some() { break; }
            next += 1;
        }
        let nodes = representatives.nodes.len();
        // Search buffers die before the final Unbuilt suffix is admitted.
        let temporary = priority_bytes.saturating_add(scratch.heap_bytes())
            .saturating_add(crate::control::inventory::vec_heap(&reach))
            .saturating_add(crate::control::inventory::vec_heap(&order));
        drop((priority, scratch, reach, order));
        work.release_scratch(temporary);
        Self::admit_rows(built, nodes, true, work)?;
        built.resize_with(nodes, || Err(RowStatus::Unbuilt));
        self.fastest = fastest;
        self.edges = edges;
        self.final_slot = final_slot;
        // Liquidation is a real first exit. It must not stop other policies
        // from closing newly admitted states on this same representation.
        if retain_rewards {
            self.interrupted = built[first..].iter().zip(&representatives.nodes[first..]).any(|(row, node)| {
                let unfinished = match row {
                    Ok(row) => row.liquidation_exit,
                    Err(status) => matches!(status, RowStatus::Unbuilt),
                };
                unfinished && !node.shape.print_exit && !policy.wealth_is_final(&node.state().core)
                    && !matches!(node.state().core.liquidation(economics.pricing.contract), Ok(true))
            });
        }
        Ok(())
    }

    pub(crate) fn finish(
        self, representatives: &Representatives, policy: &dyn ReactivePolicy, work: &mut dyn SolverWork,
    ) -> Result<JointRows> {
        let Self { mut built, counting, retain_rewards, .. } = self;
        let nodes = representatives.nodes.len();
        if nodes > built.len() {
            // Another policy or the calendar appended rows just as the work
            // limit stopped expansion. Preserve their ETFSP obligations.
            Self::admit_rows(&mut built, nodes, true, work)?;
        }
        built.resize_with(nodes, || Err(RowStatus::Unbuilt));
        // Absorbing stopped rows, by counted value.
        let codes: Vec<usize> = if counting.is_some_and(|c| c.stop == StopRule::FirstPrintOrShift) {
            let mut codes = BTreeMap::<usize, ()>::new();
            for row in built.iter().flatten() {
                for (&target, _) in row.entries.range(STOPPED..) {
                    if !codes.contains_key(&target) {
                        crate::control::inventory::reserve_tree_entry(work, &codes)?;
                        codes.insert(target, ());
                    }
                }
            }
            reserve_solver_items::<(usize, [u64; 2], Option<Interval>)>(work, codes.len())?;
            let bytes = crate::control::inventory::btree_heap(&codes);
            let sorted = codes.into_keys().collect();
            work.release_scratch(bytes);
            sorted
        } else {
            Vec::new()
        };
        let stopped: Vec<[u64; 2]> = match &counting {
            Some(counting) => codes.iter().map(|&code| stopped_counts(code, counting)).collect(),
            None => Vec::new(),
        };
        let place = |target: usize| -> usize {
            if target >= STOPPED {
                nodes + codes.binary_search(&target).expect("collected above")
            } else {
                target
            }
        };
        let boundary_rows = nodes.checked_add(stopped.len()).ok_or("generator boundary row count overflow")?;
        if retain_rewards {
            reserve_solver_items::<crate::control::value::reward_moments::RewardRow>(work, boundary_rows)?;
        }
        let mut rows = JointRows {
            reward_rows: retain_rewards.then(|| Vec::with_capacity(boundary_rows)),
            row_start: vec![0],
            column: Vec::new(),
            rate: Vec::new(),
            diagonal: Vec::new(),
            reward: Vec::new(),
            components: Vec::new(),
            price_increment: counting.map(|_| Coupling { row_start: vec![0], column: Vec::new(), value: Vec::new(), diagonal: Vec::new() }),
            status: Vec::new(),
            boundary_value: Vec::with_capacity(boundary_rows),
            stopped,
            tilt_response: counting.filter(|counting| counting.tilt_response).map(|_| [(); 2].map(|_| {
                let empty = || Coupling { row_start: vec![0], column: Vec::new(), value: Vec::new(), diagonal: Vec::new() };
                TiltCoupling { rate: empty(), increment: empty() }
            })),
        };
        let absorbing = (0..rows.stopped.len()).map(|_| Ok(Box::new(NodeRow::empty())));
        for row in built.into_iter().chain(absorbing) {
            let (mut row, status) = match row {
                Ok(row) if row.liquidation_exit => (*row, RowStatus::Unbuilt),
                Ok(row) => (*row, RowStatus::Built),
                Err(status) => (NodeRow::empty(), status),
            };
            let mut departure = 0.0;
            let marks = row.take_marks(representatives)?;
            // Monetary rows derive the CSR directly from the very same
            // marked rates. Exclude only true self marks from L.
            let source = rows.diagonal.len();
            for edge in &marks {
                if !(edge.rate.is_finite() && edge.rate > 0.0) {
                    return Err("invalid monetary transition rate".into());
                }
                if edge.target != source {
                    rows.column.push(edge.target);
                    rows.rate.push(edge.rate);
                    departure += edge.rate;
                }
            }
            let mut tilt_departure = [0.0_f64; 2];
            // BTreeMap emits increasing targets. Placement preserves that
            // order: ordinary indices are unchanged and stopped codes are
            // ranked in ascending order after all ordinary indices.
            for (&code, &(rate, increment)) in &row.entries {
                let target = place(code);
                if !(rate.is_finite() && rate >= 0.0 && increment.is_finite()) {
                    return Err("generator row entry is not finite".into());
                }
                rows.column.push(target);
                rows.rate.push(rate);
                departure += rate;
                if let Some(coupling) = &mut rows.price_increment {
                    coupling.column.push(target);
                    coupling.value.push(increment);
                }
                if let Some(response) = &mut rows.tilt_response {
                    let by_side = row.tilt.as_ref().and_then(|tilt| tilt.entries.get(&code))
                        .copied().unwrap_or_default();
                    for side in 0..2 {
                        let (rate, increment) = by_side[side];
                        if !(rate.is_finite() && increment.is_finite()) {
                            return Err(response_error("generator tilt response is not finite"));
                        }
                        response[side].rate.column.push(target);
                        response[side].rate.value.push(rate);
                        response[side].increment.column.push(target);
                        response[side].increment.value.push(increment);
                        tilt_departure[side] += rate;
                    }
                }
            }
            if row.tilt.as_ref().is_some_and(|tilt| tilt.entries.keys().any(|code| !row.entries.contains_key(code))) {
                return Err(response_error("a tilt response reaches a target the row does not"));
            }
            rows.row_start.push(rows.column.len());
            rows.diagonal.push(-departure);
            if let Some(coupling) = &mut rows.price_increment {
                coupling.row_start.push(coupling.column.len());
                coupling.diagonal.push(row.self_increment);
            }
            if let Some(response) = &mut rows.tilt_response {
                let self_increment = row.tilt.as_ref().map_or([0.0; 2], |tilt| tilt.self_increment);
                for side in 0..2 {
                    response[side].rate.row_start.push(response[side].rate.column.len());
                    response[side].rate.diagonal.push(-tilt_departure[side]);
                    response[side].increment.row_start.push(response[side].increment.column.len());
                    response[side].increment.diagonal.push(self_increment[side]);
                }
            }
            if let Some(rewards) = &mut rows.reward_rows {
                let physical = representatives.nodes.get(rewards.len()).map(|node| node.state());
                rewards.push(crate::control::value::reward_moments::RewardRow {
                    settled: physical.as_ref().is_some_and(|state|
                        !state.print_exit && policy.wealth_is_final(&state.core)),
                    price: physical.map(|state| (state.core.economic_bbo_atoms, state.core.inventory)),
                    flow: row.cash_flow,
                    marks,
                });
            }
            rows.reward.push(row.reward);
            rows.components.push(row.components);
            rows.status.push(status);
            rows.boundary_value.push(None);
        }
        if counting.is_none() {
            for (index, node) in representatives.nodes.iter().enumerate() {
                if !matches!(rows.status[index], RowStatus::Unbuilt) { continue; }
                // A policy can stop before visiting a print registered by
                // another policy, a calendar map, or its last source row.
                // Keep the stopped-packet zero-moment check in every case.
                if node.shape.print_exit {
                    rows.status[index] = RowStatus::StoppedPrint;
                } else if policy.wealth_is_final(&node.state().core) {
                    if retain_rewards && rows.row_start[index] == rows.row_start[index + 1]
                        && rows.reward_rows.as_ref().is_some_and(|reward| reward[index].marks.is_empty())
                    {
                        // There is no future monetary exposure under this same
                        // reference. Keep the incoming marked probability and
                        // cash on its source row; only the terminal row absorbs.
                        rows.status[index] = RowStatus::Built;
                    }
                }
            }
        }
        // ETFSP: a row that is not Built stops propagation inside the finite
        // projection. Its partial (truncated) marks are dropped, so its whole
        // future is its boundary responsibility: a certified envelope supplied
        // by the consumer, or no value at all. Absorbing never means zero.
        if let Some(rewards) = &mut rows.reward_rows {
            for (reward, status) in rewards.iter_mut().zip(&rows.status) {
                if *status != RowStatus::Built {
                    *reward = crate::control::value::reward_moments::RewardRow {
                        settled: reward.settled,
                        price: reward.price,
                        flow: Interval::point(0.0),
                        marks: Vec::new(),
                    };
                }
            }
        }
        rows.validate()?;
        Ok(rows)
    }
}

impl JointRows {
    /// The marked monetary rows of every row. A row that is not Built has
    /// no marks: consumers give it its ETFSP boundary terminal or None
    /// (`certified`), never a zero continuation.
    pub(crate) fn reward_rows(&self) -> Result<&[crate::control::value::reward_moments::RewardRow]> {
        self.reward_rows.as_deref().ok_or_else(|| "generator has no marked monetary rows".into())
    }

    /// Per row: whether every row it reaches is Built or a certified
    /// boundary (`boundary[i]`: an Unbuilt row whose continuation has a
    /// certificate). A Missing row (its law could not be read) is never a
    /// boundary: no finite continuation is attributed to it. A row
    /// reaching an uncertified row stays Unknown without rejecting any
    /// other row. Reverse reachability, O(rows + entries).
    /// The second column identifies one reachable uncertified dependency
    /// per refused root. Reuse the reverse-graph fill cursor for it.
    pub(crate) fn certified(&self, boundary: &[bool], work: &mut dyn SolverWork) -> Result<(Vec<bool>, Vec<usize>)> {
        self.certified_with(boundary, |_| true, work)
    }

    /// A built row can still lack an endpoint or violate the assumptions
    /// of a particular operator. Invalidate only its reverse closure.
    pub(crate) fn certified_with(&self, boundary: &[bool], built: impl Fn(usize) -> bool,
        work: &mut dyn SolverWork) -> Result<(Vec<bool>, Vec<usize>)> {
        crate::control::inventory::with_workspace(work, |(mask, cause): &(Vec<bool>, Vec<usize>)| {
            crate::control::inventory::vec_heap(mask).saturating_add(crate::control::inventory::vec_heap(cause))
        }, |work| self.reverse_certification(boundary, built, work))
    }

    fn reverse_certification(&self, boundary: &[bool], built: impl Fn(usize) -> bool, work: &mut dyn SolverWork) -> Result<(Vec<bool>, Vec<usize>)> {
        let n = self.len();
        if boundary.len() != n {
            return Err("boundary certificate mask does not match the rows".into());
        }
        work.charge(n.saturating_add(self.column.len()))?;
        reserve_solver_items::<usize>(work, n.saturating_mul(3).saturating_add(2).saturating_add(self.column.len()))?;
        let mut incoming = vec![0usize; n + 1];
        for &target in &self.column {
            incoming[target + 1] += 1;
        }
        for i in 0..n {
            incoming[i + 1] += incoming[i];
        }
        let mut fill = incoming.clone();
        let mut source = vec![0usize; self.column.len()];
        for i in 0..n {
            for entry in self.row_start[i]..self.row_start[i + 1] {
                let target = self.column[entry];
                source[fill[target]] = i;
                fill[target] += 1;
            }
        }
        reserve_solver_items::<bool>(work, n)?;
        fill.truncate(n);
        fill.fill(usize::MAX);
        let mut certified = vec![true; n];
        let mut stack = Vec::with_capacity(n);
        stack.extend((0..n).filter(|&i| match self.status[i] {
            RowStatus::Built => !built(i),
            RowStatus::Unbuilt | RowStatus::StoppedPrint => !boundary[i],
            RowStatus::Missing(_) => true,
        }));
        for &i in &stack {
            fill[i] = i;
            certified[i] = false;
        }
        // A certified boundary is a leaf: its (truncated) entries are
        // covered by its certificate, not read.
        let leaf = |i: usize| matches!(self.status[i], RowStatus::Unbuilt | RowStatus::StoppedPrint) && boundary[i];
        while let Some(j) = stack.pop() {
            for &i in &source[incoming[j]..incoming[j + 1]] {
                if certified[i] && !leaf(i) {
                    certified[i] = false;
                    fill[i] = fill[j];
                    stack.push(i);
                }
            }
        }
        Ok((certified, fill))
    }

    /// The rows `keep` (ascending, closed: every successor of a kept row
    /// is kept) as their own generator, row `keep[k]` becoming row k, with
    /// their monetary marks retargeted. One physical event structure
    /// serves every piece of a band: a piece reads the class of its
    /// Funding cursor without rebuilding it. Work and memory are admitted
    /// first; a counting extension's couplings are not restricted.
    pub(crate) fn restrict(&self, keep: &[usize], work: &mut dyn SolverWork) -> Result<Self> {
        crate::control::inventory::with_workspace(work, Self::heap_bytes, |work| self.restrict_rows(keep, work))
    }

    fn restrict_rows(&self, keep: &[usize], work: &mut dyn SolverWork) -> Result<Self> {
        let n = self.len();
        if keep.windows(2).any(|pair| pair[0] >= pair[1]) || keep.last().is_some_and(|&last| last >= n)
            || self.price_increment.is_some() || self.tilt_response.is_some() || !self.stopped.is_empty()
        {
            return Err("invalid generator restriction".into());
        }
        reserve_solver_items::<Option<usize>>(work, n)?;
        reserve_solver_items::<usize>(work, keep.len().saturating_add(1))?;
        let mut position = vec![None; n];
        for (k, &row) in keep.iter().enumerate() {
            position[row] = Some(k);
        }
        let entries: usize = keep.iter().map(|&row| self.row_start[row + 1] - self.row_start[row]).sum();
        work.charge(n.saturating_add(entries).saturating_add(keep.len()))?;
        reserve_solver_items::<(usize, f64)>(work, entries)?;
        reserve_solver_items::<(f64, Interval, ValueVector, RowStatus, Option<Interval>)>(work, keep.len())?;
        let mut out = JointRows {
            reward_rows: None,
            row_start: Vec::with_capacity(keep.len() + 1),
            column: Vec::with_capacity(entries),
            rate: Vec::with_capacity(entries),
            diagonal: Vec::with_capacity(keep.len()),
            reward: Vec::with_capacity(keep.len()),
            components: Vec::with_capacity(keep.len()),
            price_increment: None,
            status: Vec::with_capacity(keep.len()),
            boundary_value: Vec::with_capacity(keep.len()),
            stopped: Vec::new(),
            tilt_response: None,
        };
        out.row_start.push(0);
        for &row in keep {
            // A kept row that is not Built is an ETFSP boundary leaf: its
            // (truncated) entries stop at the projection's edge and its
            // continuation is the consumer's certified envelope.
            let built = self.status[row] == RowStatus::Built;
            if built {
                for entry in self.row_start[row]..self.row_start[row + 1] {
                    let target = position[self.column[entry]].ok_or("generator restriction is not closed")?;
                    out.column.push(target);
                    out.rate.push(self.rate[entry]);
                }
            }
            out.row_start.push(out.column.len());
            out.diagonal.push(if built { self.diagonal[row] } else { 0.0 });
            out.reward.push(self.reward[row]);
            out.components.push(self.components[row].clone());
            if let RowStatus::Missing(reason) = &self.status[row] {
                work.reserve(reason.len())?;
            }
            out.status.push(self.status[row].clone());
            out.boundary_value.push(self.boundary_value[row]);
        }
        if let Some(rewards) = &self.reward_rows {
            reserve_solver_items::<crate::control::value::reward_moments::RewardRow>(work, keep.len())?;
            let mut restricted = Vec::with_capacity(keep.len());
            for &row in keep {
                let source = &rewards[row];
                work.charge(source.marks.len())?;
                reserve_solver_items::<crate::control::value::reward_moments::RewardEdge>(work, source.marks.len())?;
                let mut marks = Vec::with_capacity(source.marks.len());
                for mark in &source.marks {
                    let mut mark = mark.clone();
                    mark.target = position[mark.target].ok_or("generator restriction drops a marked successor")?;
                    marks.push(mark);
                }
                restricted.push(crate::control::value::reward_moments::RewardRow { settled: source.settled, price: source.price, flow: source.flow, marks });
            }
            out.reward_rows = Some(restricted);
        }
        out.validate()?;
        Ok(out)
    }

    /// Heap retained by the sparse value generator, including row metadata
    /// and optional price and tilt couplings.
    pub(crate) fn heap_bytes(&self) -> u64 {
        use crate::control::inventory::vec_heap;
        let mut bytes = vec_heap(&self.row_start)
            .saturating_add(vec_heap(&self.column)).saturating_add(vec_heap(&self.rate))
            .saturating_add(vec_heap(&self.diagonal)).saturating_add(vec_heap(&self.reward))
            .saturating_add(vec_heap(&self.components)).saturating_add(vec_heap(&self.status))
            .saturating_add(vec_heap(&self.boundary_value))
            .saturating_add(vec_heap(&self.stopped));
        for status in &self.status {
            if let RowStatus::Missing(reason) = status {
                bytes = bytes.saturating_add(crate::control::inventory::string_heap(reason));
            }
        }
        if let Some(rewards) = &self.reward_rows {
            bytes = bytes.saturating_add(vec_heap(rewards));
            for row in rewards {
                bytes = bytes.saturating_add(vec_heap(&row.marks));
            }
        }
        if let Some(coupling) = &self.price_increment {
            bytes = bytes.saturating_add(vec_heap(&coupling.row_start)).saturating_add(vec_heap(&coupling.column))
                .saturating_add(vec_heap(&coupling.value)).saturating_add(vec_heap(&coupling.diagonal));
        }
        if let Some(response) = &self.tilt_response {
            for side in response {
                for coupling in [&side.rate, &side.increment] {
                    bytes = bytes.saturating_add(vec_heap(&coupling.row_start)).saturating_add(vec_heap(&coupling.column))
                        .saturating_add(vec_heap(&coupling.value)).saturating_add(vec_heap(&coupling.diagonal));
                }
            }
        }
        bytes
    }

    pub(crate) fn len(&self) -> usize {
        self.diagonal.len()
    }

    /// Generator structure: nonnegative finite off-diagonal entries with
    /// distinct sorted columns, no stored diagonal, rows summing to zero.
    pub(crate) fn validate(&self) -> Result<()> {
        let n = self.len();
        if self.row_start.len() != n + 1 || self.reward.len() != n || self.status.len() != n
            || self.boundary_value.len() != n
            || self.components.len() != n || self.column.len() != self.rate.len()
            || self.row_start.last() != Some(&self.column.len())
        {
            return Err("generator CSR shape".into());
        }
        for i in 0..n {
            let (start, end) = (self.row_start[i], self.row_start[i + 1]);
            let columns = &self.column[start..end];
            if columns.windows(2).any(|pair| pair[0] >= pair[1]) || columns.iter().any(|&j| j == i || j >= n)
                || self.rate[start..end].iter().any(|&rate| !(rate.is_finite() && rate >= 0.0))
            {
                return Err("generator row is not a valid generator row".into());
            }
            let departure: f64 = self.rate[start..end].iter().sum();
            if (self.diagonal[i] + departure).abs() > 4.0 * f64::EPSILON * departure.max(1.0) {
                return Err("generator row does not sum to zero".into());
            }
            if let Some(boundary) = self.boundary_value[i] {
                boundary.validate()?;
                let price_empty = self.price_increment.as_ref()
                    .is_none_or(|coupling| coupling.diagonal.get(i).is_some_and(|&value| value == 0.0));
                let tilt_empty = self.tilt_response.as_ref().is_none_or(|responses| responses.iter().all(|response| {
                    response.rate.diagonal.get(i).is_some_and(|&value| value == 0.0)
                        && response.increment.diagonal.get(i).is_some_and(|&value| value == 0.0)
                }));
                if self.status[i] != RowStatus::Unbuilt || departure != 0.0
                    || start != end || self.reward[i] != Interval::point(0.0)
                    || self.components[i] != ValueVector::zero() || !price_empty || !tilt_empty
                {
                    return Err("certified boundary must be an empty unbuilt row".into());
                }
            }
        }
        if let Some(coupling) = &self.price_increment
            && (coupling.row_start != self.row_start || coupling.column != self.column
                || coupling.value.len() != self.rate.len() || coupling.diagonal.len() != n)
        {
            return Err("generator price increment does not share the generator pattern".into());
        }
        if self.tilt_response.as_ref().is_some_and(|responses| responses.iter().any(|response| {
            [&response.rate, &response.increment].iter().any(|coupling| {
                coupling.row_start != self.row_start || coupling.column != self.column
                    || coupling.value.len() != self.rate.len() || coupling.diagonal.len() != n
            })
        })) {
            return Err("generator tilt response does not share the generator pattern".into());
        }
        // Stopped pairs are in the order of their codes (bid, then ask):
        // strictly increasing, so distinct.
        if self.stopped.len() > n || self.stopped.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("generator stopped rows are not distinct counts".into());
        }
        Ok(())
    }
}
