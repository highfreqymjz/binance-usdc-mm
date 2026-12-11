//! Shared sparse joint generator (final design §3, §4.2–4.3, §5.4; #407 A1).
//!
//! Condition-flow aggregation: a leaf's row is the exposure-weighted mean,
//! over its conditional integration points z (weights ω_z ≥ 0, W = Σω_z),
//! of the point rows. At each point every predicted event e and joint mark
//! m (rate λ_e(z) p(m|z,e)) has its changes applied in real order through
//! the private FIFO/command transitions of `joint_fill`; the frozen
//! reference policy reacts only when the Trader observes the event; the
//! successor is projected (hard, weight 1) onto the leaf of its
//! responsibility class whose box holds it:
//!
//!   L̄_ij = W⁻¹ Σ_z ω_z Σ_{e,m} λ_e p(m|z,e) w_j(z'_π),  i ≠ j,
//!   L̄_ii = −Σ_{j≠i} L̄_ij,   b̄_i = W⁻¹ Σ_z ω_z b(z),
//!
//! b(z) = Σ λ p g + running: g the scored net reward r = D_X − μR_X − νᵀc
//! of the event (X move of the pre-jump inventory with its risk, Maker
//! executions against X at the venue fee, requests), running the scored
//! capital time. A leaf's centre never generates its row, so a boundary
//! point's crossing flux is kept even when the centre's moves stay inside.
//! A real self-loop keeps its reward and price increment; the generator
//! has no virtual self-loops. A row whose event law or successor cannot be
//! read is marked, never filled with zeros or a self-loop; no probability
//! mass is dropped. No path history is expanded.
//!
//! Leaves start as one coarse leaf per responsibility class (the discrete
//! order/command structure, the public condition leaf, the signed
//! inventory) and split on numeric features with their points.
//!
//! T/C (§5.4) come from the same rows on a counting extension of the
//! target generation, by uniformization of the block system
//! g' = L g, w' = L w + L¹ g with L¹ the rate-weighted X increments of the
//! real marks (self-loop increments on the diagonal).

use super::joint_fill::{self, Change, EventPricing, State};
use crate::Result;
use crate::control::inventory::{SolverWork, reserve_solver_items};
use crate::control::interval::Interval;
use crate::control::reward::{CAPITAL_SECONDS, EconomicPrice, OperatingConstraints, REQUESTS, ValueVector};
use crate::joint::control::OrderKey;
use std::collections::BTreeMap;

/// Exact key of a strictly positive, outward-rounded wealth enclosure in
/// settlement currency. Positive binary64 bit order is numeric order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct WealthKey([u64; 2]);

impl WealthKey {
    pub(crate) const UNIT: Self = Self([1.0_f64.to_bits(); 2]);

    pub(crate) fn new(wealth: Interval) -> Result<Self> {
        wealth.validate()?;
        if wealth.lower <= 0.0 {
            return Err("Unknown: nonpositive economic wealth".into());
        }
        Ok(Self([wealth.lower.to_bits(), wealth.upper.to_bits()]))
    }

    pub(crate) fn interval(self) -> Interval {
        let [lower, upper] = self.0.map(f64::from_bits);
        Interval { lower, upper }
    }
}

/// The model state's order and market coordinates, command phases and
/// wealth enclosure. Forecasts that do not value wealth strip its axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ModelState {
    pub core: State,
    pub phase: [u8; 2],
    pub wealth: Option<WealthKey>,
    pub funding_cursor: usize,
}

impl ModelState {
    /// Strip the coordinates that are not state axes. With a counting
    /// extension the counted fills of the target generation stay.
    pub(crate) fn normalized(core: State, phase: [u8; 2], counted: Option<(usize, u64)>) -> Self {
        let mut counts = [None; 2];
        if let Some((side, count)) = counted {
            counts[side] = Some(count);
        }
        Self::normalized_counts(core, phase, counts)
    }

    /// `normalized` with the counted fills of each side (`Counting`): a
    /// count carries the `COUNT_FROZEN` bit once a freezing stop happened.
    pub(crate) fn normalized_counts(mut core: State, phase: [u8; 2], counts: [Option<u64>; 2]) -> Self {
        core.time = 0;
        core.fills = counts.map(|count| count.unwrap_or(0));
        core.sent_ns = [None; 2];
        Self { core, phase, wealth: None, funding_cursor: 0 }
    }

    /// Remove transient clocks and forecast counts without losing wealth.
    pub(crate) fn without_transient(self) -> Self {
        let mut normalized = Self::normalized(self.core, self.phase, None);
        normalized.wealth = self.wealth;
        normalized.funding_cursor = self.funding_cursor;
        normalized
    }

    pub(crate) fn advance_wealth(&mut self, change: Interval) -> Result<()> {
        self.wealth = self.wealth.map(|wealth| WealthKey::new(wealth.interval().add(change)?)).transpose()?;
        Ok(())
    }

    /// The exact identity of this state after generation renaming without
    /// counting anchors (`canonical_generations`): the form a canonical
    /// representation and a release table index it by.
    pub(crate) fn canonical(&self) -> Self {
        Self { core: canonical_generations(self.core, &identity_anchors(None)), phase: self.phase, wealth: self.wealth, funding_cursor: self.funding_cursor }
    }

    /// SHA-256 of the canonical state's complete coordinates (its derived
    /// `Debug` form lists every field): the release table's exact key of a
    /// canonical row. Equal digests are equal canonical states.
    pub(crate) fn digest(&self) -> String {
        use sha2::{Digest, Sha256};
        let text = format!("{:?}", self.canonical());
        Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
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
    ///   whether the order still works, so the bound is kept unchanged; a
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
        let seen_before = Self::of(&ModelState::normalized(*before, [0; 2], None)).orders;
        let view = Self::of(&ModelState::normalized(*core, [0; 2], None));
        // The known remainder: a shown order's; under a Cancel or Amend in
        // flight, the last one less the fills reported since (every fill
        // waits unreported until its report, `Change::Report`, or the
        // command's accepted receipt).
        for side in 0..2 {
            core.seen_remaining[side] = match view.orders[side] {
                Some(order) => Some((order.key, order.remaining)),
                None => core.seen_remaining[side].filter(|(key, _)| core.pending[side]
                    .is_some_and(|command| command.key.id == key.id)).map(|(key, lots)| {
                        let unreported = |state: &State| state.unreported[side]
                            .filter(|unreported| unreported.view.key.id == key.id).map_or(0, |unreported| unreported.lots);
                        (key, lots.saturating_sub(unreported(before).saturating_sub(unreported(core))))
                    }),
            };
        }
        for side in 0..2 {
            let Some(order) = view.orders[side] else {
                let in_flight_on_bound = core.pending[side].zip(core.ahead_bound[side])
                    .is_some_and(|(command, (key, _))| command.key.id == key.id);
                if !in_flight_on_bound {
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

/// The prediction interface (final design §1 `predict`): every event
/// channel at a representative state with its rate, joint mark law and
/// successor rule. An Err that starts with "Unknown" marks the row as
/// unavailable; it does not stop the other rows.
pub(crate) trait EventLaw {
    fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, work: &mut dyn SolverWork) -> Result<()>;
    fn disposal_depth(&self) -> Option<&super::super::model::DisposalDepthLaw> {
        None
    }
    /// The private fill price tilt this law's marks already carry
    /// (`forecast::tilt_fill_marks`): the point a tilt response is taken
    /// at. None: the marks carry none (θ⁰ = 0).
    fn fill_tilt(&self) -> Option<FillTilt> {
        None
    }
}

/// A law's private fill price tilt θ⁰ (own bids, own asks; 1/(lot·tick))
/// and the tick (atoms) its statistic S = f·ΔM is counted in.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct FillTilt {
    pub theta: [f64; 2],
    pub tick_atoms: i64,
}

/// The frozen reference policy: after an observed event, the command
/// intents it sends from the observable belief alone.
pub(crate) trait ReactivePolicy {
    fn react(&self, observed: &Observable) -> Result<Vec<Change>>;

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

/// Numeric features a leaf splits on, by named axis (`axis`): X in ticks,
/// the Mark basis M − X in ticks, the command phases, per side the order's
/// distance behind the own-side touch, its remaining lots and the lots
/// ahead, the spread, the external lots displayed at each best level and at
/// each own price behind it, per side the in-flight or waiting
/// replacement's distance and lots, the unreported lots, and the phase of
/// an in-flight reduction's answer clock.
pub(crate) const FEATURES: usize = 25;

/// The feature axes (`features`).
pub(crate) mod axis {
    pub(crate) const X: usize = 0;
    pub(crate) const BASIS: usize = 1;
    pub(crate) const PHASE: [usize; 2] = [2, 3];
    pub(crate) const BEHIND: [usize; 2] = [4, 7];
    pub(crate) const REMAINING: [usize; 2] = [5, 8];
    pub(crate) const AHEAD: [usize; 2] = [6, 9];
    pub(crate) const SPREAD: usize = 10;
    pub(crate) const TOUCH_LOTS: [usize; 2] = [11, 12];
    pub(crate) const OWN_LEVEL_LOTS: [usize; 2] = [13, 14];
    pub(crate) const REPLACEMENT_BEHIND: [usize; 2] = [15, 17];
    pub(crate) const REPLACEMENT_LOTS: [usize; 2] = [16, 18];
    pub(crate) const UNREPORTED: usize = 19;
    pub(crate) const REDUCE_PHASE: usize = 20;
    /// The in-flight reduction's requested lots, and its limit's distance
    /// inside the opposite best in ticks (a sell's limit below the bid, a
    /// buy's above the ask; 0 at the touch and for a market reduction).
    pub(crate) const REDUCE_LOTS: usize = 21;
    pub(crate) const REDUCE_LIMIT: usize = 22;
    /// The observable policy memory: a numeric feature inside the class
    /// (whether a bound exists is `SideDuty::bounded`), never a class per
    /// value (no Cartesian expansion).
    pub(crate) const AHEAD_BOUND: [usize; 2] = [23, 24];

    /// The axes that order orders economically: what decides an order's
    /// price, size or place in its queue (distance behind the touch,
    /// remaining lots, lots ahead, the spread, the displayed lots at the
    /// best and at the own price, the replacement's distance and lots).
    pub(crate) const ORDERING: [usize; 19] = [
        BEHIND[0], BEHIND[1], REMAINING[0], REMAINING[1], AHEAD[0], AHEAD[1], SPREAD,
        TOUCH_LOTS[0], TOUCH_LOTS[1], OWN_LEVEL_LOTS[0], OWN_LEVEL_LOTS[1],
        REPLACEMENT_BEHIND[0], REPLACEMENT_BEHIND[1], REPLACEMENT_LOTS[0], REPLACEMENT_LOTS[1],
        REDUCE_LOTS, REDUCE_LIMIT, AHEAD_BOUND[0], AHEAD_BOUND[1],
    ];
}

pub(crate) fn features(state: &ModelState, tick_atoms: i64) -> Result<[f64; FEATURES]> {
    if tick_atoms <= 0 {
        return Err("invalid tick for generator features".into());
    }
    let core = &state.core;
    let tick = tick_atoms as f64;
    let (x, touch) = match core.economic_bbo_atoms {
        Some([bid, ask]) => ((bid as f64 + ask as f64) / (2.0 * tick), [bid as f64 / tick, ask as f64 / tick]),
        None => (0.0, [0.0; 2]),
    };
    // The Mark read at half atoms, rounded up: the resolution the forward
    // Mark law keeps (`mark_risk::quantized_basis`), so its quantization
    // leaves the feature unchanged.
    let basis = match (core.official_mark_exact_atoms, core.economic_bbo_atoms) {
        (Some(mark), Some(_)) => {
            let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
            let twice = mark.checked_mul(2).ok_or("Official Mark overflow")?;
            let halves = twice.div_euclid(scale) + i128::from(twice.rem_euclid(scale) != 0);
            halves as f64 / 2.0 / tick - x
        }
        _ => 0.0,
    };
    let mut out = [0.0; FEATURES];
    out[axis::X] = x;
    out[axis::BASIS] = basis;
    for side in 0..2 {
        out[axis::PHASE[side]] = f64::from(state.phase[side]);
        if let Some(order) = core.orders[side] {
            let behind = if side == 0 { touch[0] - order.price_ticks as f64 } else { order.price_ticks as f64 - touch[1] };
            out[axis::BEHIND[side]] = behind;
            out[axis::REMAINING[side]] = order.remaining as f64;
            out[axis::AHEAD[side]] = order.ahead as f64;
        }
        // External lots at the best and at the own price behind it (−1
        // where untracked).
        out[axis::TOUCH_LOTS[side]] = core.touch_lots[side].map_or(-1.0, |lots| lots as f64);
        out[axis::OWN_LEVEL_LOTS[side]] = core.own_level[side].map_or(-1.0, |level| level.lots as f64);
        let replacement = core.pending[side].and_then(|command| command.replacement)
            .or_else(|| core.deferred[side].and_then(|waiting| waiting.command.replacement));
        if let Some(order) = replacement {
            out[axis::REPLACEMENT_BEHIND[side]] = if side == 0 {
                touch[0] - order.price_ticks as f64
            } else {
                order.price_ticks as f64 - touch[1]
            };
            out[axis::REPLACEMENT_LOTS[side]] = order.lots as f64;
        }
    }
    out[axis::SPREAD] = touch[1] - touch[0];
    out[axis::UNREPORTED] = core.unreported.iter().flatten().map(|report| report.lots as f64).sum();
    out[axis::REDUCE_PHASE] = core.reduce.map_or(0.0, |reduce| f64::from(reduce.phase));
    if let Some(reduce) = core.reduce
        && let Some(requested) = reduce.command.replacement
    {
        out[axis::REDUCE_LOTS] = requested.lots as f64;
        if requested.price_ticks != 0 {
            // Order side 1 sells into the bids, 0 buys from the asks.
            out[axis::REDUCE_LIMIT] = if reduce.side == 1 {
                touch[0] - requested.price_ticks as f64
            } else {
                requested.price_ticks as f64 - touch[1]
            };
        }
        // Executed lots whose report has not come are unreported lots.
        out[axis::UNREPORTED] += reduce.executed.unwrap_or(0) as f64;
    }
    for side in 0..2 {
        // The bound of the order working there; 0 without one (the class
        // says whether it exists).
        out[axis::AHEAD_BOUND[side]] = match (core.orders[side], core.ahead_bound[side]) {
            (Some(order), Some((key, lots))) if key == order.key => lots as f64,
            _ => 0.0,
        };
    }
    if out.iter().any(|value| !value.is_finite()) {
        return Err("generator feature overflow".into());
    }
    Ok(out)
}

/// A leaf of a class's numeric split tree: its support box, half-open
/// [lower, upper) on every feature, and its conditional integration points
/// (§4.2). A leaf with exposure points (ω_z > 0 from the caller's real
/// conditional stay exposure or structural model) is defined by them alone.
/// A leaf reached only through successors weights each reached point by
/// its first-order conditional stay: the arrival flux into it,
/// φ_{p,z'} = Σ_{z∈p} (ω_z/W_p) κ(z → z') per parent leaf p (per unit
/// occupation of p), weighted by its expected occupation (§4.2: stay time,
/// not event counts). One pass through a parent of departure Q enters z'
/// with probability φ/Q at an Exp(Q) time; the point then stays at its own
/// departure q until the horizon s (`Representatives::horizon_seconds`):
///
///   w = φ ∫_0^s e^{−Qt}(1 − e^{−q(s−t)})/q dt
///     = φ [(1 − e^{−Qs})/Q − (e^{−qs} − e^{−Qs})/(Q − q)]/q,
///
/// with its limits at q = Q (the difference quotient → s e^{−Qs}), q = 0
/// ((Qs − 1 + e^{−Qs})/Q²) and Q = 0 (a parent that never leaves: entries
/// spread evenly over the horizon). The parents are the other leaves: a
/// point's successor inside its own leaf is no arrival (its flux, reward,
/// fills, risk and reaction stay in the row as the self-loop increment).
/// Taking the leaf as its own parent would make the integration points
/// the leaf's whole internal reachable closure: a coarse leaf spans
/// unbounded coordinates (the mid, the spread, the displayed lots), so that
/// closure is the micro chain itself and never ends; the first-order
/// entered stay is a weighting of entries, not an occupation measure whose
/// recursion converges. What the internal drift does to the values is the
/// residual the refinement measures and splits (`refine::propose`, §4.2
/// step 3). Without a horizon the weights are the leading
/// term as s → ∞ by growth order (`stay_weights`). The parent is taken at
/// its own departure, once per pass (a first-order weighting, §4.2), not
/// times its occupation.
#[derive(Clone, Debug)]
pub(crate) struct Leaf {
    pub class: ClassKey,
    pub lower: [f64; FEATURES],
    pub upper: [f64; FEATURES],
    pub exposure: Vec<(ModelState, f64)>,
    pub arrivals: BTreeMap<ModelState, BTreeMap<usize, f64>>,
    /// q_z of the reached points, set when the leaf's row is built.
    pub departure: BTreeMap<ModelState, f64>,
    /// Q_p of each parent the arrivals come from (its row's departure; the
    /// leaf itself at its own).
    pub parent_departure: BTreeMap<usize, f64>,
    /// ∂φ/∂θ_s of the arrivals (a build with `Counting::tilt_response`),
    /// with the rounding scale they were compared at (`TiltSlope`).
    pub arrival_tilt: BTreeMap<ModelState, BTreeMap<usize, TiltSlope>>,
    /// ∂Q_p/∂θ_s of the parents.
    pub parent_departure_tilt: BTreeMap<usize, TiltSlope>,
    /// The horizon their stay weights were taken over.
    pub horizon_seconds: Option<f64>,
    /// A canonical row (`Representatives::canonical`): the one exact state
    /// it is, integrated with weight one (its row is that state's row; no
    /// arrival flux, stay weight or occupation enters it).
    pub point: Option<ModelState>,
}

/// The integration points of a row: stay weights given, or arrival flux
/// whose stay weights the row build derives from the points' departure.
#[derive(Clone, Debug)]
pub(crate) enum Integration {
    Stay(Vec<(ModelState, f64)>),
    /// Per point, its arrivals by parent.
    Arrival(Vec<(ModelState, Vec<ArrivalFlux>)>),
}

/// One parent's arrivals into one point: φ, the parent's departure Q, and
/// their slopes in the fill price tilt (zero unless the build carries the
/// tilt response).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ArrivalFlux {
    pub flux: f64,
    pub departure: f64,
    pub flux_tilt: [f64; 2],
    pub departure_tilt: [f64; 2],
}

/// The slope of one quantity in the fill price tilt, per side, and the
/// rounding scale of its sum (Σ |terms|): two slopes are the same when
/// they differ by no more than the rounding of the larger scale.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TiltSlope {
    pub slope: [f64; 2],
    pub scale: f64,
}

impl TiltSlope {
    fn same(&self, other: &Self) -> bool {
        let bound = 16.0 * f64::EPSILON * self.scale.max(other.scale);
        (0..2).all(|side| (self.slope[side] - other.slope[side]).abs() <= bound)
    }
}

impl Integration {
    fn is_empty(&self) -> bool {
        match self {
            Self::Stay(points) => points.is_empty(),
            Self::Arrival(points) => points.is_empty(),
        }
    }
}

/// The occupation (seconds) over `seconds` of a point of departure q
/// (1/s) entered from a parent of departure Q (1/s), per unit flux φ
/// (`Leaf`): ∫_0^s e^{−Qt}(1 − e^{−q(s−t)})/q dt, continuous in Q down to
/// a parent that never leaves (Q = 0: entries spread evenly over the
/// horizon). Its parents are the other leaves (`Leaf`). Below √ε of the dimensionless rates the first-order limits
/// are used (their truncation is below the rounding of the closed forms).
pub(crate) fn entered_stay(q: f64, parent: f64, seconds: f64) -> Result<f64> {
    if !(q.is_finite() && q >= 0.0 && parent.is_finite() && parent >= 0.0 && seconds.is_finite() && seconds > 0.0) {
        return Err("invalid entered-stay rates or horizon".into());
    }
    let small = f64::EPSILON.sqrt();
    let (qs, bigs) = (q * seconds, parent * seconds);
    // ∫_0^s e^{−Qt} dt.
    let entry = if bigs < small { seconds } else { -(-bigs).exp_m1() / parent };
    if qs < small {
        // ∫_0^s e^{−Qt}(s − t) dt = (Qs − 1 + e^{−Qs})/Q².
        return Ok(if bigs < small { seconds * seconds / 2.0 } else { (bigs + (-bigs).exp_m1()) / (parent * parent) });
    }
    // ∫_0^s e^{−Qt}e^{−q(s−t)} dt = (e^{−qs} − e^{−Qs})/(Q − q)
    //   = e^{−min(q,Q)s}(1 − e^{−|Q−q|s})/|Q − q|:
    // the exponent of the smaller rate, so nothing overflows.
    let (gap, low) = ((parent - q).abs(), q.min(parent));
    let quotient = if gap * seconds < small {
        seconds * (-low * seconds).exp()
    } else {
        (-low * seconds).exp() * -(-gap * seconds).exp_m1() / gap
    };
    let stay = (entry - quotient) / q;
    if !stay.is_finite() {
        return Err("entered stay is not finite".into());
    }
    // The integrand is nonnegative: only rounding goes below zero.
    Ok(stay.max(0.0))
}

/// Stay weights of arrival points (`Leaf`). Without a horizon the weights
/// are the leading term of the occupation as s → ∞, by growth order: s²/2
/// per flux for a point that never leaves entered from a parent that never
/// leaves, s/q (parent never leaves) or s/Q (point never leaves), and
/// 1/(Qq) otherwise; only the points of the highest order present carry
/// weight. Every coefficient is in the units of the finite-horizon
/// weights, so no rate is assumed.
fn stay_weights(arrivals: &[Vec<(f64, f64)>], departure: &[f64], horizon: Option<f64>) -> Result<Vec<f64>> {
    if let Some(seconds) = horizon {
        return arrivals.iter().zip(departure).map(|(parents, q)| {
            parents.iter().try_fold(0.0, |sum, &(phi, parent)| Ok(sum + phi * entered_stay(*q, parent, seconds)?))
        }).collect();
    }
    // (order, coefficient) of each point's leading term.
    let leading: Vec<(u8, f64)> = arrivals.iter().zip(departure).map(|(parents, &q)| {
        let mut best = (0u8, 0.0);
        for &(phi, parent) in parents {
            let term = match (parent > 0.0, q > 0.0) {
                (false, false) => (2, phi / 2.0),
                (false, true) => (1, phi / q),
                (true, false) => (1, phi / parent),
                (true, true) => (0, phi / (parent * q)),
            };
            if term.0 > best.0 {
                best = term;
            } else if term.0 == best.0 {
                best.1 += term.1;
            }
        }
        best
    }).collect();
    let top = leading.iter().filter(|(_, weight)| *weight > 0.0).map(|(order, _)| *order).max().unwrap_or(0);
    Ok(leading.into_iter().map(|(order, weight)| if order == top { weight } else { 0.0 }).collect())
}

/// The divided difference f[x₀, …, x_n] of f(x) = e^{s x} (nodes ≤ 0,
/// n ≤ 3): the integral of e^{Σ x_i t_i} over the simplex Σ t_i = s. The
/// entered stay (`entered_stay`) is f[0, −Q, −q], and repeating a node
/// differentiates in it: ∂/∂Q = −f[0, −Q, −Q, −q], ∂/∂q = −f[0, −Q, −q, −q].
/// Nodes spread over more than one unit of 1/s split at the outer pair
/// (both parts positive and at least a factor e apart, so the difference
/// loses at most a few bits); closer nodes sum the Taylor series about
/// their center c, f[x] = e^{sc} Σ_{m≥0} s^{n+m} h_m(x − c)/(n+m)!, h_m
/// the complete homogeneous polynomials, |x_i − c| ≤ 1/(2s), so the tail
/// past m is at most s^n/n! · 2/((m+1)! 2^{m+1}). The series stops once
/// that bound is at most ε (f64::EPSILON) times the partial sum: a relative
/// truncation of at most ε, below the rounding of the sum itself.
fn exp_divided_difference(seconds: f64, nodes: &[f64]) -> Result<f64> {
    if !(seconds.is_finite() && seconds > 0.0) || nodes.is_empty() || nodes.len() > 4
        || nodes.iter().any(|node| !(node.is_finite() && *node <= 0.0))
    {
        return Err("invalid divided difference".into());
    }
    let mut sorted = [0.0; 4];
    sorted[..nodes.len()].copy_from_slice(nodes);
    let sorted = &mut sorted[..nodes.len()];
    sorted.sort_unstable_by(f64::total_cmp);
    fn divided(s: f64, nodes: &[f64]) -> f64 {
        let n = nodes.len() - 1;
        let spread = nodes[n] - nodes[0];
        if spread * s > 1.0 {
            return (divided(s, &nodes[1..]) - divided(s, &nodes[..n])) / spread;
        }
        let center = (nodes[0] + nodes[n]) / 2.0;
        // s^{n}/n!, then s^{n+m}/(n+m)! along m.
        let mut coefficient = (1..=n).fold(1.0, |product, k| product * s / k as f64);
        let leading = coefficient;
        // h_m over the prefixes x_0..x_j, updated in place along m.
        let mut prefix = [1.0_f64; 4];
        let mut sum = coefficient;
        let mut tail = 2.0 * leading / 2.0;
        let mut m = 0usize;
        while tail > f64::EPSILON * sum.abs() {
            m += 1;
            let mut previous = 0.0;
            for j in 0..=n {
                prefix[j] = previous + (nodes[j] - center) * prefix[j];
                previous = prefix[j];
            }
            coefficient *= s / (n + m) as f64;
            sum += coefficient * prefix[n];
            // s^n/n! · 2/((m+1)! 2^{m+1}).
            tail *= 1.0 / (2.0 * (m + 1) as f64);
        }
        (s * center).exp() * sum
    }
    let value = divided(seconds, sorted);
    if !(value.is_finite() && value >= 0.0) {
        return Err("divided difference is not finite".into());
    }
    Ok(value)
}

/// ∂/∂q and ∂/∂Q of the entered stay per unit flux (`entered_stay`).
fn entered_stay_slopes(q: f64, parent: f64, seconds: f64) -> Result<(f64, f64)> {
    if !(q.is_finite() && q >= 0.0 && parent.is_finite() && parent >= 0.0) {
        return Err("invalid entered-stay rates".into());
    }
    Ok((
        -exp_divided_difference(seconds, &[0.0, -parent, -q, -q])?,
        -exp_divided_difference(seconds, &[0.0, -parent, -parent, -q])?,
    ))
}

/// ∂ω_z/∂θ_s of the stay weights of arrival points (`stay_weights`), from
/// the slopes of the arrivals φ, of the parents' departures Q and of the
/// points' own departures q: ω_z = Σ_p φ_p g(q_z, Q_p) is differentiated
/// term by term; without a horizon, the leading term of the highest order
/// present (the order does not move under a small tilt).
fn stay_weight_slopes(
    arrivals: &[Vec<ArrivalFlux>], departure: &[f64], departure_tilt: &[[f64; 2]], horizon: Option<f64>,
) -> Result<Vec<[f64; 2]>> {
    if let Some(seconds) = horizon {
        return arrivals.iter().zip(departure).zip(departure_tilt).map(|((parents, &q), dq)| {
            let mut slope = [0.0; 2];
            for arrival in parents {
                let stay = entered_stay(q, arrival.departure, seconds)?;
                let (by_q, by_parent) = entered_stay_slopes(q, arrival.departure, seconds)?;
                for side in 0..2 {
                    slope[side] += arrival.flux_tilt[side] * stay
                        + arrival.flux * (by_q * dq[side] + by_parent * arrival.departure_tilt[side]);
                }
            }
            Ok(slope)
        }).collect();
    }
    // (order, coefficient, slope) of each point's leading term.
    let leading: Vec<(u8, f64, [f64; 2])> = arrivals.iter().zip(departure).zip(departure_tilt).map(|((parents, &q), dq)| {
        let mut best = (0u8, 0.0, [0.0; 2]);
        for arrival in parents {
            let (phi, parent, dphi, dparent) = (arrival.flux, arrival.departure, arrival.flux_tilt, arrival.departure_tilt);
            let term = match (parent > 0.0, q > 0.0) {
                (false, false) => (2, phi / 2.0, dphi.map(|value| value / 2.0)),
                (false, true) => (1, phi / q, [0, 1].map(|side| dphi[side] / q - phi * dq[side] / (q * q))),
                (true, false) => (1, phi / parent, [0, 1].map(|side| dphi[side] / parent - phi * dparent[side] / (parent * parent))),
                (true, true) => (0, phi / (parent * q), [0, 1].map(|side| {
                    dphi[side] / (parent * q) - phi * dparent[side] / (parent * parent * q) - phi * dq[side] / (parent * q * q)
                })),
            };
            if term.0 > best.0 {
                best = term;
            } else if term.0 == best.0 {
                best.1 += term.1;
                for side in 0..2 {
                    best.2[side] += term.2[side];
                }
            }
        }
        best
    }).collect();
    let top = leading.iter().filter(|(_, weight, _)| *weight > 0.0).map(|(order, _, _)| *order).max().unwrap_or(0);
    Ok(leading.into_iter().map(|(order, _, slope)| if order == top { slope } else { [0.0; 2] }).collect())
}

impl Leaf {
    /// Drop the reached points' arrivals, departures and their tilt slopes.
    pub(crate) fn forget_arrivals(&mut self) {
        self.arrivals.clear();
        self.departure.clear();
        self.parent_departure.clear();
        self.arrival_tilt.clear();
        self.parent_departure_tilt.clear();
    }

    fn contains(&self, point: &[f64; FEATURES]) -> bool {
        (0..FEATURES).all(|axis| self.lower[axis] <= point[axis] && point[axis] < self.upper[axis])
    }

    /// The integration points of the row and their stay weights ω_z. A
    /// reached leaf whose row was not built yet has no stay weights.
    pub(crate) fn points(&self) -> Vec<(ModelState, f64)> {
        match self.integration() {
            Integration::Stay(points) => points,
            Integration::Arrival(points) => {
                let Some(departure) = points.iter().map(|(state, _)| self.departure.get(state).copied()).collect::<Option<Vec<f64>>>()
                else {
                    return Vec::new();
                };
                let arrivals: Vec<Vec<(f64, f64)>> = points.iter()
                    .map(|(_, parents)| parents.iter().map(|arrival| (arrival.flux, arrival.departure)).collect()).collect();
                // Validated when the row was built; a failure here reads as
                // no stay weights (the row would not have been built).
                let Ok(weights) = stay_weights(&arrivals, &departure, self.horizon_seconds) else { return Vec::new() };
                points.iter().zip(weights)
                    .map(|((state, _), weight)| (*state, weight))
                    .filter(|(_, weight)| *weight > 0.0)
                    .collect()
            }
        }
    }

    /// The row's integration: the exposure points, or the arrival flux by
    /// parent (another leaf) with the parent's departure.
    pub(crate) fn integration(&self) -> Integration {
        if !self.exposure.is_empty() {
            return Integration::Stay(self.exposure.clone());
        }
        if let Some(point) = self.point {
            return Integration::Stay(vec![(point, 1.0)]);
        }
        Integration::Arrival(self.arrivals.iter()
            .map(|(state, by_parent)| (*state, by_parent.iter()
                .filter(|(_, flux)| **flux > 0.0)
                .filter_map(|(&parent, &flux)| self.parent_departure.get(&parent).map(|&departure| ArrivalFlux {
                    flux,
                    departure,
                    flux_tilt: self.arrival_tilt.get(state).and_then(|by_parent| by_parent.get(&parent)).map_or([0.0; 2], |tilt| tilt.slope),
                    departure_tilt: self.parent_departure_tilt.get(&parent).map_or([0.0; 2], |tilt| tilt.slope),
                }))
                .collect::<Vec<_>>()))
            .filter(|(_, parents)| !parents.is_empty())
            .collect())
    }

    /// The coarse leaf of a class: its whole feature space, no points.
    pub(crate) fn whole(class: ClassKey) -> Self {
        Self {
            class,
            lower: [f64::NEG_INFINITY; FEATURES],
            upper: [f64::INFINITY; FEATURES],
            exposure: Vec::new(),
            arrivals: BTreeMap::new(),
            departure: BTreeMap::new(),
            parent_departure: BTreeMap::new(),
            arrival_tilt: BTreeMap::new(),
            parent_departure_tilt: BTreeMap::new(),
            horizon_seconds: None,
            point: None,
        }
    }
}

/// The leaf set: leaves grouped by class. The leaves of one class
/// partition its feature space, so the hard projection is unique.
#[derive(Clone, Debug, Default)]
pub(crate) struct Representatives {
    pub leaves: Vec<Leaf>,
    /// Leaves by class and by the integer values of the exact axes.
    by_class: BTreeMap<(ClassKey, Vec<i64>), Vec<usize>>,
    /// Feature axes resolved exactly (`with_exact_axes`).
    exact_axes: Vec<usize>,
    /// The remaining time the rows serve (seconds, positive and finite;
    /// `build_rows` refuses any other): the horizon of the reached points'
    /// stay weights (`Leaf`). None: the long-run weights.
    pub horizon_seconds: Option<f64>,
    /// Canonical rows (`canonical`): each exact canonical state reached is
    /// its own row, by state.
    canonical: bool,
    by_state: BTreeMap<ModelState, usize>,
    /// The resources refused a further canonical row: states not yet rows
    /// fall in their class's certified aggregate leaves from then on.
    pub(crate) canonical_exhausted: bool,
}

impl Representatives {
    /// Heap bytes of the leaf set (memory accounting of a resident
    /// release, A2/A4): Vec buffers exactly, B-tree maps by their bound
    /// (`inventory::btree_heap`), nested heaps included.
    pub(crate) fn heap_bytes(&self) -> u64 {
        use crate::control::inventory::{btree_heap, vec_heap};
        let mut bytes = vec_heap(&self.leaves).saturating_add(vec_heap(&self.exact_axes)).saturating_add(btree_heap(&self.by_class))
            .saturating_add(btree_heap(&self.by_state));
        for ((_, values), rows) in &self.by_class {
            bytes = bytes.saturating_add(vec_heap(values)).saturating_add(vec_heap(rows));
        }
        for leaf in &self.leaves {
            bytes = bytes.saturating_add(vec_heap(&leaf.exposure)).saturating_add(btree_heap(&leaf.arrivals))
                .saturating_add(btree_heap(&leaf.departure)).saturating_add(btree_heap(&leaf.parent_departure))
                .saturating_add(btree_heap(&leaf.arrival_tilt)).saturating_add(btree_heap(&leaf.parent_departure_tilt));
            for parents in leaf.arrivals.values() {
                bytes = bytes.saturating_add(btree_heap(parents));
            }
            for parents in leaf.arrival_tilt.values() {
                bytes = bytes.saturating_add(btree_heap(parents));
            }
        }
        bytes
    }
}

pub(crate) enum Projection {
    Leaf(usize),
    /// A class with no leaf yet: closure adds its coarse leaf.
    NewClass,
}

impl Representatives {
    /// A representation that resolves the given feature axes exactly
    /// (e.g. a counted order's `axis::AHEAD` and `axis::REMAINING`): each
    /// integer value on them opens its own leaf, [v, v + 1) on that axis
    /// within the class, as if part of the class; the other axes aggregate
    /// as usual. A queue that moves (ahead − 1) then reaches another leaf
    /// instead of folding back into its own as a self-loop. Every leaf this
    /// opens during a build is admitted against the resources first; past
    /// them the row is Unknown, never truncated. Only on an empty
    /// representation.
    pub(crate) fn with_exact_axes(mut self, axes: &[usize]) -> Result<Self> {
        if !self.leaves.is_empty() || axes.iter().any(|&axis| axis >= FEATURES) || axes.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("exact axes are set on an empty representation, ascending and within the features".into());
        }
        self.exact_axes = axes.to_vec();
        Ok(self)
    }

    /// The canonical representation (final design: the canonical sparse
    /// Markov reward process): every canonical state reached from the
    /// exposure is its own row, built once from its own events; states are
    /// identified exactly after generation renaming (`ModelState::
    /// canonical`). The rows are the canonical generator itself, solved
    /// directly: no occupation, stay weight or aggregation enters. Only
    /// when the resources refuse a further row (`canonical_exhausted`) do
    /// later states fall in their class's aggregate leaves, whose error the
    /// residual refinement certifies.
    pub(crate) fn canonical() -> Self {
        Self { canonical: true, ..Self::default() }
    }

    pub(crate) fn is_canonical(&self) -> bool {
        self.canonical
    }

    /// The exact axes' integer values of a feature point.
    fn exact_key(&self, point: &[f64; FEATURES]) -> Result<Vec<i64>> {
        self.exact_axes.iter().map(|&axis| {
            let value = point[axis];
            if !(value.is_finite() && value.fract() == 0.0 && value.abs() < 2f64.powi(53)) {
                return Err("an exact axis holds a value that is not an integer".into());
            }
            Ok(value as i64)
        }).collect()
    }

    pub(crate) fn project(&self, state: &ModelState, tick_atoms: i64) -> Result<Projection> {
        if self.canonical && let Some(&leaf) = self.by_state.get(&state.canonical()) {
            return Ok(Projection::Leaf(leaf));
        }
        if state.wealth.is_some() {
            return Ok(Projection::NewClass);
        }
        let point = features(state, tick_atoms)?;
        let Some(leaves) = self.by_class.get(&(ClassKey::of(state), self.exact_key(&point)?)) else {
            return Ok(Projection::NewClass);
        };
        let mut found = leaves.iter().copied().filter(|&leaf| self.leaves[leaf].contains(&point));
        let leaf = found.next().ok_or("generator class leaves do not cover a successor")?;
        if found.next().is_some() {
            return Err("generator class leaves overlap".into());
        }
        Ok(Projection::Leaf(leaf))
    }

    /// A new canonical row for `state` (not yet a row).
    fn add_canonical(&mut self, state: &ModelState) -> Result<usize> {
        let state = state.canonical();
        if self.by_state.contains_key(&state) {
            return Err("canonical state already has its row".into());
        }
        let index = self.leaves.len();
        let mut leaf = Leaf::whole(ClassKey::of(&state));
        leaf.point = Some(state);
        self.leaves.push(leaf);
        self.by_state.insert(state, index);
        Ok(index)
    }

    /// A state reached by a row's expansion that is no row yet: its own
    /// canonical row while the resources admit one, else its class's
    /// aggregate leaf (opened if the class has none).
    pub(crate) fn admit(&mut self, state: &ModelState, tick_atoms: i64, work: &mut dyn SolverWork) -> Result<usize> {
        if self.canonical && !self.canonical_exhausted {
            let refused = work.refusals();
            match reserve_solver_items::<Leaf>(work, 1) {
                Ok(()) => return self.add_canonical(state),
                Err(_) if state.wealth.is_none() && work.refused_since(refused) => {
                    work.recovered();
                    self.canonical_exhausted = true;
                }
                Err(reason) => return Err(reason),
            }
        }
        match self.project(state, tick_atoms)? {
            Projection::Leaf(leaf) => Ok(leaf),
            Projection::NewClass => self.add_class(state, tick_atoms),
        }
    }

    /// The coarse leaf of a new class, covering its whole feature space.
    fn add_class(&mut self, state: &ModelState, tick_atoms: i64) -> Result<usize> {
        if state.wealth.is_some() {
            return Err("Unknown: no certified projection for a wealth state".into());
        }
        let class = ClassKey::of(state);
        let exact = self.exact_key(&features(state, tick_atoms)?)?;
        let key = (class, exact);
        if self.by_class.contains_key(&key) {
            return Err("generator class already has leaves".into());
        }
        let index = self.leaves.len();
        let mut leaf = Leaf::whole(class);
        for (&axis, &value) in self.exact_axes.iter().zip(&key.1) {
            leaf.lower[axis] = value as f64;
            leaf.upper[axis] = (value + 1) as f64;
        }
        self.leaves.push(leaf);
        self.by_class.insert(key, vec![index]);
        Ok(index)
    }

    /// The key of a leaf: its class and the exact axes' values of its box.
    fn key_of(&self, leaf: &Leaf) -> (ClassKey, Vec<i64>) {
        (leaf.class, self.exact_axes.iter().map(|&axis| leaf.lower[axis] as i64).collect())
    }

    /// Add one conditional exposure point with weight ω_z > 0 (stay time
    /// or a declared target condition distribution) to the leaf holding
    /// it, opening its class's coarse leaf if needed. The same point twice
    /// adds its weights.
    pub(crate) fn add_exposure(&mut self, state: ModelState, weight: f64, tick_atoms: i64) -> Result<usize> {
        if !(weight.is_finite() && weight > 0.0) {
            return Err("generator exposure weight must be positive and finite".into());
        }
        let mut normalized = ModelState::normalized_counts(state.core, state.phase, state.core.fills.map(Some));
        normalized.wealth = state.wealth;
        normalized.funding_cursor = state.funding_cursor;
        if state != normalized {
            return Err("generator exposure point carries coordinates that are not state axes".into());
        }
        let leaf = if self.canonical {
            let state = state.canonical();
            match self.by_state.get(&state) {
                Some(&leaf) => leaf,
                None => self.add_canonical(&state)?,
            }
        } else {
            match self.project(&state, tick_atoms)? {
                Projection::Leaf(leaf) => leaf,
                Projection::NewClass => self.add_class(&state, tick_atoms)?,
            }
        };
        let state = if self.canonical { state.canonical() } else { state };
        let points = &mut self.leaves[leaf].exposure;
        match points.iter_mut().find(|(point, _)| *point == state) {
            Some((_, existing)) => *existing += weight,
            None => points.push((state, weight)),
        }
        Ok(leaf)
    }

    pub(crate) fn split(&mut self, index: usize, axis: usize, boundary: f64, tick: i64) -> Result<()> {
        let leaf = &self.leaves[index];
        if leaf.point.is_some() {
            return Err("a canonical row is one state: nothing to split".into());
        }
        if !(leaf.lower[axis] < boundary && boundary < leaf.upper[axis]) {
            return Err("economic refinement boundary outside its leaf".into());
        }
        let mut right = Leaf::whole(leaf.class);
        right.lower = leaf.lower;
        right.upper = leaf.upper;
        right.lower[axis] = boundary;
        let mut left_points = Vec::new();
        for point in leaf.points() {
            if features(&point.0, tick)?[axis] < boundary {
                left_points.push(point);
            } else {
                right.exposure.push(point);
            }
        }
        if left_points.is_empty() || right.exposure.is_empty() {
            return Err("economic refinement would create an empty leaf".into());
        }
        let leaf = &mut self.leaves[index];
        leaf.upper[axis] = boundary;
        leaf.exposure = left_points;
        leaf.forget_arrivals();
        let right_index = self.leaves.len();
        let key = self.key_of(&right);
        self.by_class.get_mut(&key).ok_or("missing refinement class")?.push(right_index);
        self.leaves.push(right);
        Ok(())
    }

    /// The leaves that share a leaf's class and exact values: the leaves
    /// it can be a sibling of.
    pub(crate) fn siblings_of(&self, leaf: usize) -> &[usize] {
        self.leaves.get(leaf).and_then(|leaf| self.by_class.get(&self.key_of(leaf))).map_or(&[], Vec::as_slice)
    }

    /// The axis on which two leaves of one class are adjacent siblings:
    /// their boxes agree on every other axis and touch on this one, so
    /// their union is again a box of the class's partition.
    pub(crate) fn sibling_axis(&self, first: usize, second: usize) -> Option<usize> {
        let (a, b) = (self.leaves.get(first)?, self.leaves.get(second)?);
        if first == second || a.class != b.class {
            return None;
        }
        let mut axis = None;
        for k in 0..FEATURES {
            if a.lower[k] == b.lower[k] && a.upper[k] == b.upper[k] {
                continue;
            }
            if axis.is_some() || !(a.upper[k] == b.lower[k] || b.upper[k] == a.lower[k]) {
                return None;
            }
            axis = Some(k);
        }
        axis
    }

    /// Merge the sibling `absorbed` into `kept` (§4.2 step 3 "合并无价值兄弟
    /// 叶"): the union box, both leaves' exposure points (the same state
    /// adds its weights). Arrival weights are cleared on every leaf: they
    /// name parent rows, which the rebuild that must follow recomputes.
    /// Leaf indices above `absorbed` move down by one.
    pub(crate) fn merge(&mut self, kept: usize, absorbed: usize) -> Result<()> {
        if self.leaves[kept].point.is_some() || self.leaves[absorbed].point.is_some() {
            return Err("canonical rows are exact states: they are never merged".into());
        }
        let axis = self.sibling_axis(kept, absorbed).ok_or("merged leaves are not siblings of one class")?;
        let other = self.leaves[absorbed].clone();
        if self.leaves[kept].exposure.is_empty() != other.exposure.is_empty() {
            return Err("merged siblings mix exposure and reached points".into());
        }
        let leaf = &mut self.leaves[kept];
        leaf.lower[axis] = leaf.lower[axis].min(other.lower[axis]);
        leaf.upper[axis] = leaf.upper[axis].max(other.upper[axis]);
        for (state, weight) in other.exposure {
            match leaf.exposure.iter_mut().find(|(point, _)| *point == state) {
                Some((_, existing)) => *existing += weight,
                None => leaf.exposure.push((state, weight)),
            }
        }
        self.leaves.remove(absorbed);
        self.by_class.clear();
        for index in 0..self.leaves.len() {
            self.leaves[index].forget_arrivals();
            let key = self.key_of(&self.leaves[index]);
            self.by_class.entry(key).or_default().push(index);
        }
        Ok(())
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
    /// Only the horizon ends the count (a reference the tests compare the
    /// production stopping rules against).
    #[cfg(test)]
    Horizon,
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

impl StopRule {
    fn stops(self, mark: &JointMark) -> bool {
        match self {
            #[cfg(test)]
            Self::Horizon => false,
            Self::FirstPrintOrShift | Self::FreezeCountAtFirstPrintOrShift => {
                let own = mark.changes.iter().any(|change| matches!(change,
                    Change::Resolve { .. } | Change::Receipt { .. } | Change::Reduction { .. }));
                !own && mark.changes.iter().any(|change| matches!(change, Change::EconomicBbo(_)))
            }
        }
    }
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

/// Economic inputs of the rows: the event pricing, the authorized prices
/// of the scored reward, the price tick, and the calendar segment start
/// the fee schedule and reserves are read at.
pub(crate) struct RowEconomics<'a> {
    pub pricing: EventPricing<'a>,
    pub constraints: &'a OperatingConstraints,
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
        constraints: &'a OperatingConstraints, tick_atoms: i64, segment_ns: u64,
    ) -> Result<(Self, Option<u64>)> {
        let maker_fee = crate::control::reward::MakerFee::new(contract, segment_ns)?
            .with_fee_residual_law(&model.execution.fee_residual)?;
        Ok((Self {
            pricing: EventPricing { contract, maker_fee, taker_fee: None },
            constraints, tick_atoms, segment_ns,
        }, fee_schedule_until(contract, segment_ns)?))
    }

    /// The disposal segment's economics: the same Maker law as `ordinary`
    /// and the official taker fee of the same schedule (the authorized
    /// disposal's reductions take liquidity; no private Maker residual on
    /// taker executions). Same usable-until instant.
    pub(crate) fn disposal(
        contract: &'a crate::contracts::Contract, model: &crate::control::model::Model,
        constraints: &'a OperatingConstraints, tick_atoms: i64, segment_ns: u64,
    ) -> Result<(Self, Option<u64>)> {
        let (mut economics, until) = Self::ordinary(contract, model, constraints, tick_atoms, segment_ns)?;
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
    /// The work budget stopped before this row was built.
    Unbuilt,
}

/// The sparse generator, rewards and (on request) the X increment block L¹
/// of one build. Off-diagonal entries are CSR by row; the diagonal is
/// separate.
#[derive(Clone, Debug)]
pub(crate) struct JointRows {
    pub row_start: Vec<usize>,
    pub column: Vec<usize>,
    pub rate: Vec<f64>,
    pub diagonal: Vec<f64>,
    /// Reward rate b_i with its enclosure. Funded value rows use log wealth
    /// per second.
    pub reward: Vec<Interval>,
    /// Unscored components of b_i: profit, running risk, resources.
    pub components: Vec<ValueVector>,
    /// L¹: rate-weighted X increments in ticks, CSR off-diagonal plus the
    /// diagonal of real self-loops. Built with a counting extension.
    pub price_increment: Option<Coupling>,
    pub status: Vec<RowStatus>,
    /// The counted pair (bid, ask) of each absorbing stopped row, appended
    /// after the leaf rows (a counting extension with an absorbing stop).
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

struct Successor {
    state: ModelState,
    reward: ValueVector,
    x_increment: f64,
}

/// Apply one mark from a representative: its changes in order, then the
/// policy's reaction if the Trader observes the event.
fn apply_mark(
    from: &ModelState,
    mark: &JointMark,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
) -> Result<Successor> {
    let mut next = from.core;
    let mut reward = ValueVector::zero();
    let mut cash = Interval::point(0.0);
    let (start_counts, frozen) = from.counts();
    let mut counted = counting.map(|_| start_counts);
    let x_before = x_ticks(&from.core, economics.tick_atoms);
    let mut apply = |next: &mut State, change: Change, reward: &mut ValueVector, counted: &mut Option<[u64; 2]>| -> Result<()> {
        match change {
            Change::EconomicBbo(bbo) => {
                let before = price(next)?;
                next.economic_bbo_atoms = bbo;
                let (_, risk) = crate::control::reward::economic_quote_change(
                    economics.pricing.contract, economics.pricing.quantity_atoms(next.inventory)?, before, price(next)?,
                )?;
                reward.running_risk = reward.running_risk.add(risk)?;
            }
            Change::OfficialMark { exact_atoms } => {
                crate::control::reward::AccountingMark::from_exact_atoms(exact_atoms)?;
                next.official_mark_exact_atoms = Some(exact_atoms);
            }
            Change::Reduction { side, filled_lots, cost_ticks, .. } => {
                // Priced against X before the position moves.
                let x = price(next)?;
                next.apply_change([0; 2], change)?;
                let (_, net_cash) = economics.pricing.taker_reduction(x, side, filled_lots, cost_ticks)?;
                cash = cash.add(net_cash)?;
            }
            change => {
                if matches!(change, Change::Send { .. }) {
                    reward.resources[REQUESTS] = reward.resources[REQUESTS].add(Interval::point(1.0))?;
                }
                if let Some(fill) = next.apply_change([0; 2], change)? {
                    let (_, net_cash) = economics.pricing.maker_execution(price(next)?, fill)?;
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
        apply(&mut next, change, &mut reward, &mut counted)?;
    }
    let phase = mark.phase.unwrap_or(from.phase);
    next.market = mark.condition;
    let mut opens_order = false;
    if mark.observed {
        Observable::observe(&from.core, &mut next, economics.tick_atoms);
        let view = Observable::of(&ModelState::normalized(next, phase, None));
        for change in policy.react(&view)? {
            if !matches!(change, Change::Send { .. } | Change::Abandon { .. }) {
                return Err("reference policy may only send or abandon command intents".into());
            }
            opens_order |= matches!(change, Change::Send { command, .. }
                if matches!(command.kind, joint_fill::CommandKind::Post | joint_fill::CommandKind::Amend { .. }));
            apply(&mut next, change, &mut reward, &mut counted)?;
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
    let freezes = counting.is_some_and(|counting| counting.stop == StopRule::FreezeCountAtFirstPrintOrShift && counting.stop.stops(mark));
    let counts = match (counting, counted) {
        (Some(counting), Some(counts)) => [0, 1].map(|side| counting.targets[side].map(|_| {
            counts[side] | if frozen || freezes { COUNT_FROZEN } else { 0 }
        })),
        _ => [None; 2],
    };
    let next = canonical_generations(next, &identity_anchors(counting));
    let mut state = ModelState::normalized_counts(next, phase, counts);
    state.wealth = from.wealth;
    state.funding_cursor = from.funding_cursor;
    state.advance_wealth(reward.profit)?;
    if let Some(wealth) = state.wealth.filter(|_| opens_order) {
        require_reaction_capital(&state.core, wealth, economics)?;
    }
    Ok(Successor { state, reward, x_increment })
}

/// Certify the modeled margin and fee obligations against the closing
/// wealth cut. A failed path makes the proposed reaction unavailable; it
/// must not let the policy choose a different action using latent state.
fn require_reaction_capital(state: &State, wealth: WealthKey, economics: &RowEconomics<'_>) -> Result<()> {
    let contract = economics.pricing.contract;
    let mark_atoms = margin_mark_atoms(state)?.ok_or("Unknown: a funded reaction lacks an Official Mark")?;
    let mark = state.official_mark_exact_atoms.map(crate::control::reward::AccountingMark::from_exact_atoms).transpose()?;
    let position = economics.pricing.quantity_atoms(state.inventory)?;
    let basis = crate::control::reward::inventory_basis(contract, position, price(state)?, mark)?;
    let marked_equity = wealth.interval().sub(basis)?;
    let required_atoms = economics.pricing.capital_atoms(state, mark_atoms, economics.segment_ns)?;
    let scale = 10_i128.checked_pow(u32::from(contract.money_decimals)).ok_or("settlement money scale overflow")?;
    let required = Interval::from_integer(required_atoms).div_positive(Interval::from_integer(scale))?;
    if required.upper > marked_equity.lower {
        return Err("Unknown: modeled margin and order fees exceed certified reaction equity".into());
    }
    Ok(())
}

/// The successor of one mark under a reaction policy and its reward, as
/// the rows apply it (no counting extension): what a policy improvement
/// scores per candidate reaction.
pub(crate) fn mark_successor(
    from: &ModelState, mark: &JointMark, policy: &dyn ReactivePolicy, economics: &RowEconomics<'_>,
) -> Result<(ModelState, ValueVector)> {
    let successor = apply_mark(from, mark, policy, economics, None)?;
    let mut reward = successor.reward;
    if let Some(wealth) = from.wealth {
        let (_, growth) = crate::control::reward::log_wealth_transition(wealth.interval(), reward.profit)?;
        reward = ValueVector::zero();
        reward.profit = growth;
    }
    Ok((successor.state, reward))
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

/// How a row build treats successors outside the current leaves and
/// which successor points it records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Row construction: a successor of a new class opens its coarse leaf;
    /// the flux into points of leaves without exposure is recorded (their
    /// arrival weights).
    Expand,
    /// Pointwise rows on a fixed representation: no new class, nothing
    /// recorded.
    Closed,
    /// Pointwise rows on a fixed representation, recording the flux into
    /// every successor point of every leaf (refinement entry flux).
    Record,
}

/// One leaf's aggregated row before CSR assembly.
#[derive(Clone, Debug)]
pub(crate) struct LeafRow {
    entries: BTreeMap<usize, (f64, f64)>,
    self_increment: f64,
    /// The tilt response of the entries, per side: (∂rate, ∂rate·ΔX) by
    /// target, and ∂ of the self-loop increment (a counting extension with
    /// `tilt_response`).
    tilt: Option<Box<TiltRow>>,
    components: ValueVector,
    reward: Interval,
    /// Flux ω_z/W κ into each reached successor point, by target leaf.
    outflow: BTreeMap<usize, BTreeMap<ModelState, f64>>,
    /// Joint marks enumerated: the work this row costs to build.
    marks: usize,
    /// q_z of each integration point: its rate of leaving its state.
    departure: Vec<(ModelState, f64)>,
}

impl LeafRow {
    /// The scored reward rate b of the row.
    pub(crate) fn reward(&self) -> Interval {
        self.reward
    }

    /// Off-diagonal rates by target leaf (self-loops excluded).
    pub(crate) fn rates(&self) -> impl Iterator<Item = (usize, f64)> + '_ {
        self.entries.iter().map(|(&target, &(rate, _))| (target, rate))
    }

    /// Recorded flux into successor points, by target leaf.
    pub(crate) fn outflow(&self) -> &BTreeMap<usize, BTreeMap<ModelState, f64>> {
        &self.outflow
    }

    /// The marks enumerated building the row.
    pub(crate) fn marks(&self) -> usize {
        self.marks
    }

    fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
            self_increment: 0.0,
            tilt: None,
            components: ValueVector::zero(),
            reward: Interval::point(0.0),
            outflow: BTreeMap::new(),
            marks: 0,
            departure: Vec::new(),
        }
    }

    /// self += share · point (a point row built with unit weight).
    fn add_scaled(&mut self, point: &LeafRow, share: f64) -> Result<()> {
        for (&target, &(rate, increment)) in &point.entries {
            let entry = self.entries.entry(target).or_insert((0.0, 0.0));
            entry.0 += share * rate;
            entry.1 += share * increment;
        }
        self.self_increment += share * point.self_increment;
        if let Some(point_tilt) = &point.tilt {
            let tilt = self.tilt.get_or_insert_with(Box::default);
            for (&target, by_side) in &point_tilt.entries {
                let entry = tilt.entries.entry(target).or_default();
                for side in 0..2 {
                    entry[side].0 += share * by_side[side].0;
                    entry[side].1 += share * by_side[side].1;
                }
            }
            for side in 0..2 {
                tilt.self_increment[side] += share * point_tilt.self_increment[side];
            }
            for (&target, successors) in &point_tilt.outflow {
                let into = tilt.outflow.entry(target).or_default();
                for (state, flux) in successors {
                    let entry = into.entry(*state).or_default();
                    for side in 0..2 {
                        entry.slope[side] += share * flux.slope[side];
                    }
                    entry.scale += share * flux.scale;
                }
            }
        }
        self.components = self.components.add(&point.components.scale(Interval::point(share))?)?;
        self.reward = self.reward.add(point.reward.scale(share)?)?;
        for (&target, successors) in &point.outflow {
            let into = self.outflow.entry(target).or_default();
            for (state, flux) in successors {
                *into.entry(*state).or_insert(0.0) += share * flux;
            }
        }
        self.marks = self.marks.saturating_add(point.marks);
        Ok(())
    }
}

impl LeafRow {
    /// self.tilt += ∂share · point: the response of the row through the
    /// slope of a point's integration weight (its rates, increments and
    /// recorded flux at unit weight).
    fn add_share_slope(&mut self, point: &LeafRow, slope: [f64; 2]) {
        if slope == [0.0; 2] {
            return;
        }
        let tilt = self.tilt.get_or_insert_with(Box::default);
        for (&target, &(rate, increment)) in &point.entries {
            let entry = tilt.entries.entry(target).or_default();
            for side in 0..2 {
                entry[side].0 += slope[side] * rate;
                entry[side].1 += slope[side] * increment;
            }
        }
        for side in 0..2 {
            tilt.self_increment[side] += slope[side] * point.self_increment;
        }
        let magnitude = slope[0].abs().max(slope[1].abs());
        for (&target, successors) in &point.outflow {
            let into = tilt.outflow.entry(target).or_default();
            for (state, flux) in successors {
                let entry = into.entry(*state).or_default();
                for side in 0..2 {
                    entry.slope[side] += slope[side] * flux;
                }
                entry.scale += magnitude * flux;
            }
        }
    }
}

/// The tilt response of one leaf row (`LeafRow::tilt`).
#[derive(Clone, Debug, Default)]
struct TiltRow {
    entries: BTreeMap<usize, [(f64, f64); 2]>,
    self_increment: [f64; 2],
    /// ∂ of the recorded flux into successor points, by target leaf.
    outflow: BTreeMap<usize, BTreeMap<ModelState, TiltSlope>>,
    /// ∂q_z of a point row (not aggregated over the leaf's points).
    departure: [f64; 2],
}

/// The row of one integration point with unit weight, and its departure
/// rate q_z (marks whose successor is another state).
#[allow(clippy::too_many_arguments)]
fn point_row(
    representatives: &mut Representatives,
    index: usize,
    state: &ModelState,
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    work: &mut dyn SolverWork,
    reach: Reach,
    events: &mut Vec<PredictedEvent>,
    scratch: &mut crate::control::forecast::TiltScratch,
) -> Result<(LeafRow, f64)> {
    let mut row = LeafRow::empty();
    if counting.is_none() && state.wealth.is_some() && policy.wealth_is_final(&state.core) {
        return Ok((row, 0.0));
    }
    let mut departure = 0.0;
    let canonical_self = ModelState { core: canonical_generations(state.core, &identity_anchors(counting)), phase: state.phase, wealth: state.wealth, funding_cursor: state.funding_cursor };
    events.clear();
    law.predict(state, events, work)?;
    if state.wealth.is_none() {
        // Legacy non-wealth fixtures and statistical reads keep their
        // diagnostic resource accounting.
        if let Some(mark) = margin_mark_atoms(&state.core)? {
            let hold = economics.pricing.hold(&state.core, mark, Interval::point(1.0), economics.segment_ns)?;
            row.components.resources[CAPITAL_SECONDS] = row.components.resources[CAPITAL_SECONDS]
                .add(hold.resources[CAPITAL_SECONDS])?;
            row.reward = row.reward.add(economics.constraints.score(&hold)?)?;
        } else if state.core.inventory != 0 || !state.core.settled() {
            return Err("Unknown: a state with exposure has no Official Mark for its capital".into());
        }
    }
    let respond = counting.is_some_and(|counting| counting.tilt_response);
    if respond {
        // The statistic is counted in the tick the law tilted with.
        if let Some(tilt) = law.fill_tilt()
            && tilt.tick_atoms != economics.tick_atoms
        {
            return Err(response_error("the law's fill price tilt is in another tick"));
        }
        scratch.admit(events.iter().map(|event| event.marks.len()).max().unwrap_or(0), work)?;
        row.tilt = Some(Box::default());
    }
    for event in events.iter() {
        if !(event.rate.is_finite() && event.rate >= 0.0) {
            return Err("invalid predicted event rate".into());
        }
        let mass: f64 = event.marks.iter().map(|mark| mark.probability).sum();
        if event.marks.iter().any(|mark| !(0.0..=1.0).contains(&mark.probability))
            || (mass - 1.0).abs() > 64.0 * f64::EPSILON * event.marks.len().max(1) as f64
        {
            return Err("predicted joint marks are not one normalized law".into());
        }
        work.charge(event.marks.len().max(1))?;
        row.marks = row.marks.saturating_add(event.marks.len().max(1));
        if respond {
            // ∂p_θ(m)/∂θ_s of the event's (already tilted) marks: the same
            // grouping and statistic the tilt applies.
            crate::control::forecast::tilt_slopes(state, &event.marks, economics.tick_atoms, scratch).map_err(response_error)?;
        }
        for (position, mark) in event.marks.iter().enumerate() {
            let flux = event.rate * mark.probability;
            if flux == 0.0 {
                continue;
            }
            let mut successor = apply_mark(state, mark, policy, economics, counting)?;
            let scored = if let Some(wealth) = state.wealth {
                crate::control::reward::log_wealth_transition(wealth.interval(), successor.reward.profit)?.1
            } else {
                economics.constraints.score(&successor.reward)?
            };
            row.reward = row.reward.add(scored.scale(flux)?)?;
            row.components = row.components.add(&successor.reward.scale(Interval::point(flux))?)?;
            if counting.is_none() {
                successor.state = policy.continuation_state(successor.state);
            }
            let stopped = counting.filter(|counting| counting.stop == StopRule::FirstPrintOrShift && counting.stop.stops(mark));
            let target = if let Some(counting) = stopped {
                stopped_index(successor.state.counts().0, &counting)?
            } else {
                let projected = representatives.project(&successor.state, economics.tick_atoms)?;
                let exact = matches!(projected, Projection::Leaf(target) if representatives.leaves[target].point.is_some());
                if representatives.is_canonical() && !exact && reach == Reach::Expand {
                    // A canonical state first reached: its own row while the
                    // resources admit it (`Representatives::admit`).
                    let added = representatives.admit(&successor.state, economics.tick_atoms, work)?;
                    if added >= STOPPED {
                        return Err("generator leaf count overflow".into());
                    }
                    added
                } else {
                match projected {
                    Projection::Leaf(target) => target,
                    Projection::NewClass if reach == Reach::Expand => {
                        let refused = work.refusals();
                        if let Err(reason) = reserve_solver_items::<Leaf>(work, 1) {
                            // Exact leaves are not truncated: past the
                            // resources the row is Unknown (and the build
                            // stops on the refusal, `build_rows`).
                            if !representatives.exact_axes.is_empty() && work.refused_since(refused) {
                                return Err(format!("Unknown: exact leaves exceed the resources ({reason})").into());
                            }
                            return Err(reason);
                        }
                        let added = representatives.add_class(&successor.state, economics.tick_atoms)?;
                        if added >= STOPPED {
                            return Err("generator leaf count overflow".into());
                        }
                        added
                    }
                    Projection::NewClass => return Err("Unknown: residual point reaches an unpublished class".into()),
                }
                }
            };
            // Compared up to identity renaming: an exposure point keeps the
            // Core's generations, its successors are canonical.
            let departs = stopped.is_some() || successor.state != canonical_self;
            if departs {
                departure += flux;
            }
            if target == index {
                row.self_increment += flux * successor.x_increment;
            } else {
                let entry = row.entries.entry(target).or_insert((0.0, 0.0));
                entry.0 += flux;
                entry.1 += flux * successor.x_increment;
            }
            let slope = if respond { scratch.slopes[position] } else { [0.0; 2] };
            if let Some(tilt) = row.tilt.as_deref_mut() {
                for side in 0..2 {
                    let response = event.rate * slope[side];
                    if departs {
                        tilt.departure[side] += response;
                    }
                    if target == index {
                        tilt.self_increment[side] += response * successor.x_increment;
                    } else {
                        let entry = &mut tilt.entries.entry(target).or_default()[side];
                        entry.0 += response;
                        entry.1 += response * successor.x_increment;
                    }
                }
            }
            // A real self-loop that leaves the state unchanged is no arrival.
            let record = target < STOPPED && successor.state != *state && match reach {
                // Only arrivals into another leaf become its points (`Leaf`).
                // A canonical row is its own state: no arrival weights.
                Reach::Expand => target != index && representatives.leaves[target].exposure.is_empty()
                    && representatives.leaves[target].point.is_none(),
                Reach::Closed => false,
                Reach::Record => true,
            };
            if record {
                reserve_solver_items::<(ModelState, f64)>(work, 1)?;
                *row.outflow.entry(target).or_default().entry(successor.state).or_insert(0.0) += flux;
                if let Some(tilt) = row.tilt.as_deref_mut() {
                    reserve_solver_items::<(ModelState, TiltSlope)>(work, 1)?;
                    let entry = tilt.outflow.entry(target).or_default().entry(successor.state).or_default();
                    for side in 0..2 {
                        entry.slope[side] += event.rate * slope[side];
                    }
                    entry.scale += event.rate * slope[0].abs().max(slope[1].abs());
                }
            }
        }
    }
    Ok((row, departure))
}

/// L̄_ij, b̄_i of one leaf: every integration point z with its stay weight
/// ω_z/W (given, or the entered occupation of arrival points,
/// `stay_weights`), every predicted event and
/// joint mark at z, applied in real order with the reaction on observed
/// events, projected to its leaf.
#[allow(clippy::too_many_arguments)]
pub(crate) fn leaf_row(
    representatives: &mut Representatives,
    index: usize,
    points: &Integration,
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    work: &mut dyn SolverWork,
    reach: Reach,
) -> Result<LeafRow> {
    let (states, given, arrivals): (Vec<ModelState>, Vec<f64>, Option<Vec<Vec<ArrivalFlux>>>) = match points {
        Integration::Stay(points) => (points.iter().map(|(state, _)| *state).collect(), points.iter().map(|(_, weight)| *weight).collect(), None),
        Integration::Arrival(points) => (
            points.iter().map(|(state, _)| *state).collect(), Vec::new(),
            Some(points.iter().map(|(_, parents)| parents.clone()).collect()),
        ),
    };
    if given.iter().chain(arrivals.iter().flatten().flatten().flat_map(|arrival| [&arrival.flux, &arrival.departure]))
        .any(|value| !(value.is_finite() && *value >= 0.0))
    {
        return Err("invalid integration weight".into());
    }
    if arrivals.iter().flatten().flatten().flat_map(|arrival| arrival.flux_tilt.iter().chain(&arrival.departure_tilt))
        .any(|value| !value.is_finite())
    {
        return Err(response_error("invalid integration weight slope"));
    }
    reserve_solver_items::<LeafRow>(work, states.len())?;
    let mut rows = Vec::with_capacity(states.len());
    let mut departure = Vec::with_capacity(states.len());
    let mut events = Vec::new();
    let mut scratch = crate::control::forecast::TiltScratch::default();
    for state in &states {
        let (row, q) = point_row(representatives, index, state, law, policy, economics, counting, work, reach, &mut events, &mut scratch)?;
        rows.push(row);
        departure.push(q);
    }
    let respond = counting.is_some_and(|counting| counting.tilt_response);
    let (weights, weight_slopes) = match &arrivals {
        Some(arrivals) => {
            let pairs: Vec<Vec<(f64, f64)>> = arrivals.iter()
                .map(|parents| parents.iter().map(|arrival| (arrival.flux, arrival.departure)).collect()).collect();
            let weights = stay_weights(&pairs, &departure, representatives.horizon_seconds)?;
            // ∂ω_z through the arrivals, the parents' departures and the
            // points' own departures.
            let slopes = if respond {
                let departure_tilt: Vec<[f64; 2]> = rows.iter().map(|row| row.tilt.as_ref().map_or([0.0; 2], |tilt| tilt.departure)).collect();
                stay_weight_slopes(arrivals, &departure, &departure_tilt, representatives.horizon_seconds).map_err(response_error)?
            } else {
                Vec::new()
            };
            (weights, slopes)
        }
        // Given stay weights do not move with the tilt.
        None => (given, Vec::new()),
    };
    let total: f64 = weights.iter().sum();
    if !(total.is_finite() && total > 0.0) {
        return Err("Unknown: no conditional exposure reaches this leaf".into());
    }
    // ∂(ω_z/W) = (∂ω_z − (ω_z/W) ∂W)/W.
    let total_slope: [f64; 2] = [0, 1].map(|side| weight_slopes.iter().map(|slope| slope[side]).sum::<f64>());
    if total_slope.iter().chain(weight_slopes.iter().flatten()).any(|value| !value.is_finite()) {
        return Err(response_error("stay weight slope is not finite"));
    }
    let mut row = LeafRow::empty();
    if respond {
        row.tilt = Some(Box::default());
    }
    for (position, (point, weight)) in rows.iter().zip(&weights).enumerate() {
        if *weight > 0.0 {
            let share = weight / total;
            row.add_scaled(point, share)?;
            if let Some(slope) = weight_slopes.get(position) {
                row.add_share_slope(point, [0, 1].map(|side| (slope[side] - share * total_slope[side]) / total));
            }
        } else {
            row.marks = row.marks.saturating_add(point.marks);
        }
    }
    row.departure = states.iter().copied().zip(departure).collect();
    Ok(row)
}

/// What one parent sends into one reached leaf: the flux per successor
/// point, the parent's departure, and (a build with the tilt response)
/// their slopes.
struct ParentArrivals<'a> {
    flux: &'a BTreeMap<ModelState, f64>,
    flux_tilt: Option<&'a BTreeMap<ModelState, TiltSlope>>,
    departure: f64,
    departure_tilt: Option<TiltSlope>,
}

/// Replace the arrivals one parent sends into one reached leaf; true when
/// they, or their tilt slopes, changed beyond rounding.
fn replace_arrivals(leaf: &mut Leaf, parent: usize, sent: &ParentArrivals<'_>) -> bool {
    let (flux, departure) = (sent.flux, sent.departure);
    let departure_tilt = sent.departure_tilt.filter(|_| !flux.is_empty());
    let departure_changed = !flux.is_empty() && leaf.parent_departure.get(&parent)
        .is_none_or(|old| (old - departure).abs() > 16.0 * f64::EPSILON * old.abs().max(departure.abs()))
        || match (leaf.parent_departure_tilt.get(&parent), &departure_tilt) {
            (None, None) => false,
            (Some(old), Some(new)) => !old.same(new),
            _ => true,
        };
    if flux.is_empty() {
        leaf.parent_departure.remove(&parent);
    } else {
        leaf.parent_departure.insert(parent, departure);
    }
    match departure_tilt {
        Some(tilt) => leaf.parent_departure_tilt.insert(parent, tilt),
        None => leaf.parent_departure_tilt.remove(&parent),
    };
    let old: BTreeMap<ModelState, f64> = leaf.arrivals.iter()
        .filter_map(|(state, by_parent)| by_parent.get(&parent).map(|value| (*state, *value)))
        .collect();
    let old_tilt: BTreeMap<ModelState, TiltSlope> = leaf.arrival_tilt.iter()
        .filter_map(|(state, by_parent)| by_parent.get(&parent).map(|value| (*state, *value)))
        .collect();
    let new_tilt: BTreeMap<ModelState, TiltSlope> = sent.flux_tilt.map(|tilt| {
        tilt.iter().filter(|(state, _)| flux.contains_key(state)).map(|(state, value)| (*state, *value)).collect()
    }).unwrap_or_default();
    let same = old.len() == flux.len() && old.iter().zip(flux).all(|((a, x), (b, y))| {
        a == b && (x - y).abs() <= 16.0 * f64::EPSILON * x.abs().max(y.abs())
    }) && old_tilt.len() == new_tilt.len() && old_tilt.iter().zip(&new_tilt).all(|((a, x), (b, y))| a == b && x.same(y));
    if same {
        return departure_changed;
    }
    for by_parent in leaf.arrivals.values_mut() {
        by_parent.remove(&parent);
    }
    leaf.arrivals.retain(|_, by_parent| !by_parent.is_empty());
    for by_parent in leaf.arrival_tilt.values_mut() {
        by_parent.remove(&parent);
    }
    leaf.arrival_tilt.retain(|_, by_parent| !by_parent.is_empty());
    for (state, value) in flux {
        leaf.arrivals.entry(*state).or_default().insert(parent, *value);
    }
    for (state, value) in new_tilt {
        leaf.arrival_tilt.entry(state).or_default().insert(parent, value);
    }
    true
}

/// Build the condition-flow rows (§4.2) of every leaf: the caller's
/// exposure leaves, and each leaf reached from them, until the reached
/// points and their arrival weights are stationary or the work stops.
/// Rows are rebuilt whenever a reached leaf's integration points change.
/// A counting extension with a stopping rule appends one absorbing row per
/// counted value a stopping mark reaches (`JointRows::stopped`).
pub(crate) fn build_rows(
    representatives: &mut Representatives,
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    work: &mut dyn SolverWork,
) -> Result<JointRows> {
    if representatives.leaves.iter().all(|leaf| leaf.exposure.is_empty()) {
        return Err("generator build needs conditional exposure points".into());
    }
    if representatives.horizon_seconds.is_some_and(|seconds| !(seconds.is_finite() && seconds > 0.0)) {
        return Err("the stay-weight horizon must be positive and finite".into());
    }
    for leaf in &mut representatives.leaves {
        if counting.is_none() && leaf.exposure.iter().any(|(state, _)| state.core.fills != [0; 2]) {
            return Err("generator exposure carries cumulative fills without a counting extension".into());
        }
        leaf.forget_arrivals();
    }
    let mut built: Vec<Option<std::result::Result<LeafRow, RowStatus>>> = Vec::new();
    let mut dirty: std::collections::BTreeSet<usize> = (0..representatives.leaves.len()).collect();
    // Leaves whose row was Unknown in this build. Missing is absorbing: a
    // row that built would send the flux that brought the point making it
    // Unknown, so only Missing is consistent; rebuilding it after the
    // retraction would alternate the two forever.
    let mut missing: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
    let mut exhausted = false;
    while let Some(index) = dirty.pop_first() {
        built.resize_with(representatives.leaves.len(), || None);
        if missing.contains(&index) {
            continue;
        }
        let points = representatives.leaves[index].integration();
        if points.is_empty() {
            // Reached by nothing yet: built when arrivals come.
            built[index] = None;
            continue;
        }
        let refused = work.refusals();
        let before = representatives.leaves.len();
        let row = leaf_row(representatives, index, &points, law, policy, economics, counting, work, Reach::Expand);
        // Rows opened by this expansion: a canonical row is built once from
        // its own state; an aggregate leaf waits for its arrivals.
        dirty.extend(before..representatives.leaves.len());
        let row = match row {
            Ok(row) => Ok(row),
            Err(_) if work.refused_since(refused) => {
                work.recovered();
                exhausted = true;
                dirty.insert(index);
                break;
            }
            Err(error) if unknown(&error) => {
                missing.insert(index);
                Err(RowStatus::Missing(error))
            }
            Err(error) => return Err(error),
        };
        if let Ok(row) = &row
            && representatives.leaves[index].exposure.is_empty()
        {
            representatives.leaves[index].departure = row.departure.iter().copied().collect();
            representatives.leaves[index].horizon_seconds = representatives.horizon_seconds;
        }
        let (no_outflow, no_flux) = (BTreeMap::new(), BTreeMap::new());
        let outflow = row.as_ref().map_or(&no_outflow, |row| &row.outflow);
        let tilt = row.as_ref().ok().and_then(|row| row.tilt.as_deref());
        // The parent's departure Q, its row's rate of leaving the leaf.
        // Its slope: the sum of the rate slopes off the diagonal. A leaf
        // is not its own parent (`Leaf`).
        let parent_departure = row.as_ref().map_or(0.0, |row| row.entries.values().map(|(rate, _)| rate).sum::<f64>());
        let departure_tilt = tilt.map(|tilt| TiltSlope {
            slope: [0, 1].map(|side| tilt.entries.values().map(|by_side| by_side[side].0).sum::<f64>()),
            scale: tilt.entries.values().map(|by_side| by_side[0].0.abs().max(by_side[1].0.abs())).sum::<f64>(),
        });
        for target in 0..representatives.leaves.len() {
            if target == index || !representatives.leaves[target].exposure.is_empty() || representatives.leaves[target].point.is_some() {
                continue;
            }
            let sent = ParentArrivals {
                flux: outflow.get(&target).unwrap_or(&no_flux),
                flux_tilt: tilt.and_then(|tilt| tilt.outflow.get(&target)),
                departure: parent_departure,
                departure_tilt,
            };
            if replace_arrivals(&mut representatives.leaves[target], index, &sent) {
                dirty.insert(target);
            }
        }
        built.resize_with(representatives.leaves.len(), || None);
        built[index] = Some(row);
    }
    built.resize_with(representatives.leaves.len(), || None);
    if exhausted {
        for &index in &dirty {
            built[index] = Some(Err(RowStatus::Unbuilt));
        }
    }
    let leaves = representatives.leaves.len();
    // Absorbing stopped rows, by counted value.
    let codes: Vec<usize> = built.iter().flatten().flatten()
        .flat_map(|row| row.entries.keys().copied().filter(|&target| target >= STOPPED))
        .collect::<std::collections::BTreeSet<usize>>().into_iter().collect();
    let stopped: Vec<[u64; 2]> = match &counting {
        Some(counting) => codes.iter().map(|&code| stopped_counts(code, counting)).collect(),
        None => Vec::new(),
    };
    let place = |target: usize| -> usize {
        if target >= STOPPED {
            leaves + codes.binary_search(&target).expect("collected above")
        } else {
            target
        }
    };
    let mut rows = JointRows {
        row_start: vec![0],
        column: Vec::new(),
        rate: Vec::new(),
        diagonal: Vec::new(),
        reward: Vec::new(),
        components: Vec::new(),
        price_increment: counting.map(|_| Coupling { row_start: vec![0], column: Vec::new(), value: Vec::new(), diagonal: Vec::new() }),
        status: Vec::new(),
        stopped: stopped.clone(),
        tilt_response: counting.filter(|counting| counting.tilt_response).map(|_| [(); 2].map(|_| {
            let empty = || Coupling { row_start: vec![0], column: Vec::new(), value: Vec::new(), diagonal: Vec::new() };
            TiltCoupling { rate: empty(), increment: empty() }
        })),
    };
    let absorbing = (0..stopped.len()).map(|_| Some(Ok(LeafRow::empty())));
    for row in built.into_iter().chain(absorbing) {
        let row = row.unwrap_or_else(|| Err(RowStatus::Missing("Unknown: no conditional exposure reaches this leaf".into())));
        let (row, status) = match row {
            Ok(row) => (row, RowStatus::Built),
            Err(status) => (LeafRow::empty(), status),
        };
        reserve_solver_items::<(usize, f64)>(work, row.entries.len())?;
        if rows.tilt_response.is_some() {
            // Two couplings per side on L's pattern, and the placed map.
            reserve_solver_items::<(usize, f64)>(work, row.entries.len().saturating_mul(5))?;
        }
        let mut entries: Vec<(usize, (f64, f64))> = row.entries.iter().map(|(&target, &value)| (place(target), value)).collect();
        entries.sort_unstable_by_key(|(target, _)| *target);
        let mut departure = 0.0;
        // The tilt response on L's pattern (a mark reaching a target with
        // zero mass has no response): by placed target, per side.
        let tilt_entries: BTreeMap<usize, [(f64, f64); 2]> = row.tilt.as_ref()
            .map(|tilt| tilt.entries.iter().map(|(&target, &value)| (place(target), value)).collect())
            .unwrap_or_default();
        let mut tilt_departure = [0.0_f64; 2];
        for (target, (rate, increment)) in entries {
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
                let by_side = tilt_entries.get(&target).copied().unwrap_or_default();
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
        if tilt_entries.keys().any(|target| rows.column[rows.row_start[rows.row_start.len() - 1]..].binary_search(target).is_err()) {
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
        rows.reward.push(row.reward);
        rows.components.push(row.components);
        rows.status.push(status);
    }
    rows.validate()?;
    Ok(rows)
}

impl JointRows {
    /// Rows from CSR off-diagonal rates and scored rewards: the diagonal is
    /// minus each row's departure (rows sum to zero), every row is built,
    /// no components, price increment or stopped rows. The generator
    /// structure is validated (nonnegative finite off-diagonal entries,
    /// distinct sorted columns, no stored diagonal). The tests' constructor
    /// of small known generators.
    #[cfg(test)]
    pub(crate) fn from_csr(row_start: Vec<usize>, column: Vec<usize>, rate: Vec<f64>, reward: Vec<Interval>) -> Result<Self> {
        let n = reward.len();
        if row_start.len() != n + 1 || row_start.first() != Some(&0) || row_start.windows(2).any(|pair| pair[0] > pair[1])
            || row_start.last() != Some(&column.len()) || column.len() != rate.len()
        {
            return Err("generator CSR shape".into());
        }
        let diagonal = (0..n).map(|i| -rate[row_start[i]..row_start[i + 1]].iter().sum::<f64>()).collect();
        let rows = Self {
            row_start, column, rate, diagonal, reward,
            components: vec![ValueVector::zero(); n],
            price_increment: None,
            status: vec![RowStatus::Built; n],
            stopped: Vec::new(),
            tilt_response: None,
        };
        rows.validate()?;
        Ok(rows)
    }

    pub(crate) fn len(&self) -> usize {
        self.diagonal.len()
    }

    /// Generator structure: nonnegative finite off-diagonal entries with
    /// distinct sorted columns, no stored diagonal, rows summing to zero.
    pub(crate) fn validate(&self) -> Result<()> {
        let n = self.len();
        if self.row_start.len() != n + 1 || self.reward.len() != n || self.status.len() != n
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
        }
        if let Some(coupling) = &self.price_increment
            && (coupling.row_start != self.row_start || coupling.column != self.column
                || coupling.value.len() != self.rate.len() || coupling.diagonal.len() != n)
        {
            return Err("generator price increment does not share the generator pattern".into());
        }
        // Stopped pairs are in the order of their codes (bid, then ask):
        // strictly increasing, so distinct.
        if self.stopped.len() > n || self.stopped.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err("generator stopped rows are not distinct counts".into());
        }
        Ok(())
    }
}
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use joint_fill::tests::test_contract;

    pub(crate) fn constraints() -> OperatingConstraints {
        OperatingConstraints {
            running_risk: 0.5,
            resources: vec![0.25, 0.0],
        }
    }

    pub(crate) fn base() -> ModelState {
        let mark = crate::facts::OfficialMark::from_venue(100, 0, 0, 1).unwrap();
        let core = State {
            market: 0,
            economic_bbo_atoms: Some([100, 101]),
            touch_lots: [None; 2],
            own_level: [None; 2],
            official_mark_exact_atoms: Some(mark.exact_atoms().unwrap()),
            time: 0,
            orders: [None; 2],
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
        };
        ModelState::normalized(core, [0; 2], None)
    }

    /// The forward Mark law's whole-atom bases (`mark_risk::quantized_basis`)
    /// leave the margin's Mark and the basis feature as they are, bit for
    /// bit, at either parity of the BBO sum and for bases on and between
    /// atoms of either sign.
    #[test]
    fn quantized_bases_keep_the_margin_and_the_basis_feature() {
        let scale = 10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE));
        let mut seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for trial in 0..4000 {
            let bid = 1000 + (next() % 7) as i64;
            let bbo = [bid, bid + 1 + (next() % 4) as i64];
            let mid = i128::from(bbo[0] + bbo[1]) * scale;
            // An exact Mark within ten atoms of the mid, on and between atoms.
            let offsets = [0, 1, scale / 2, scale - 1, scale / 2 + 1, scale / 3];
            let sign = if trial % 2 == 0 { 1 } else { -1 };
            let mark = mid / 2 + sign * ((i128::from((next() % 10) as u8)) * scale + offsets[trial % offsets.len()]);
            let raw = 2 * mark - mid;
            let quantized = crate::control::mark_risk::quantized_basis(raw).unwrap();
            assert_eq!(quantized.rem_euclid(scale), 0);
            assert!(quantized >= raw && quantized - raw < scale);
            let at = |exact: i128| {
                let mut state = base();
                state.core.economic_bbo_atoms = Some(bbo);
                state.core.official_mark_exact_atoms = Some(exact);
                state
            };
            assert_eq!((mid + quantized) % 2, 0);
            let (exact, forward) = (at(mark), at((mid + quantized) / 2));
            assert_eq!(margin_mark_atoms(&exact.core).unwrap(), margin_mark_atoms(&forward.core).unwrap(), "trial {trial}");
            let (a, b) = (features(&exact, 1).unwrap(), features(&forward, 1).unwrap());
            assert_eq!(a[axis::BASIS].to_bits(), b[axis::BASIS].to_bits(), "trial {trial}");
        }
    }

    pub(crate) fn order(id: u64, price_ticks: i64, remaining: u64) -> joint_fill::Order {
        joint_fill::Order { key: OrderKey { id, generation: 1 }, price_ticks, ahead: 0, remaining }
    }

    pub(crate) struct Wait;
    impl ReactivePolicy for Wait {
        fn react(&self, _: &Observable) -> Result<Vec<Change>> {
            Ok(Vec::new())
        }
    }

    pub(crate) struct Law(pub(crate) Box<dyn Fn(&ModelState) -> Result<Vec<PredictedEvent>>>);
    impl EventLaw for Law {
        fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, _: &mut dyn SolverWork) -> Result<()> {
            out.extend((self.0)(state)?);
            Ok(())
        }
    }

    pub(crate) fn mark(probability: f64, changes: Vec<Change>, observed: bool) -> JointMark {
        JointMark { probability, changes, condition: 0, phase: None, observed }
    }

    /// Service of a working order with nothing ahead, reported at once.
    pub(crate) fn execution(side: usize, price_ticks: i64, lots: u64) -> [Change; 2] {
        [Change::Serve { side, price_ticks, lots }, Change::Report { side }]
    }

    pub(crate) fn economics(contract: &crate::contracts::Contract, constraints: &OperatingConstraints) -> RowEconomics<'static> {
        // Leaked for the test's lifetime only.
        let contract: &'static crate::contracts::Contract = Box::leak(Box::new(contract.clone()));
        let constraints: &'static OperatingConstraints = Box::leak(Box::new(constraints.clone()));
        RowEconomics {
            pricing: EventPricing {
                contract, maker_fee: crate::control::reward::MakerFee::new(contract, 1_000_000).unwrap(), taker_fee: None,
            },
            constraints,
            tick_atoms: 1,
            segment_ns: 1_000_000,
        }
    }

    pub(crate) fn state_of(leaf: &Leaf) -> ModelState {
        leaf.points()[0].0
    }

    pub(crate) fn successor_mass(rows: &JointRows, from: usize, to: usize) -> f64 {
        (rows.row_start[from]..rows.row_start[from + 1])
            .find(|&entry| rows.column[entry] == to).map_or(0.0, |entry| rows.rate[entry])
    }

    /// §8: two joint laws of (K_b, K_a) ∈ {0,1,2}² with the same uniform
    /// marginals and E[K_b K_a] = 1 but different E[min(1,K_b) min(1,K_a)]
    /// (17/36 and 15/36). The rows keep the joint law of the one event.
    #[test]
    fn one_public_event_acts_on_both_sides_with_its_joint_law() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut start = base();
        start.core.orders = [Some(order(1, 100, 1)), Some(order(2, 101, 1))];
        let truncated = |sign: f64| -> f64 {
            let a = [1.0, -2.0, 1.0];
            let b = [1.0, -1.0, 0.0];
            let law = move |kb: usize, ka: usize| 1.0 / 9.0 + sign * a[kb] * b[ka] / 36.0;
            let marks = (0..3).flat_map(|kb| (0..3).map(move |ka| (kb, ka))).map(|(kb, ka)| {
                let mut changes = Vec::new();
                if kb > 0 {
                    changes.extend(execution(0, 100, 1));
                }
                if ka > 0 {
                    changes.extend(execution(1, 101, 1));
                }
                mark(law(kb, ka), changes, true)
            }).collect::<Vec<_>>();
            let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders == start.core.orders {
                vec![PredictedEvent { rate: 1.0, marks: marks.clone() }]
            } else {
                Vec::new()
            })));
            let mut representatives = Representatives::default();
            representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
            // Both sides filled once: the flat successor with no orders.
            let both = representatives.leaves.iter().position(|leaf| state_of(leaf).core.orders == [None; 2]).unwrap();
            successor_mass(&rows, 0, both)
        };
        let plus = truncated(1.0);
        let minus = truncated(-1.0);
        assert!((plus - 17.0 / 36.0).abs() < 1e-12, "{plus}");
        assert!((minus - 15.0 / 36.0).abs() < 1e-12, "{minus}");
    }

    struct Refill;
    impl ReactivePolicy for Refill {
        fn react(&self, observed: &Observable) -> Result<Vec<Change>> {
            Ok(if observed.orders[0].is_none() && observed.in_flight[0].is_none() && observed.inventory == 1 {
                vec![Change::Send { side: 0, command: joint_fill::PendingCommand {
                    id: 9,
                    kind: joint_fill::CommandKind::Post,
                    key: OrderKey { id: 3, generation: 1 },
                    replacement: Some(joint_fill::RequestedOrder { price_ticks: 99, lots: 1 }),
                } }]
            } else {
                Vec::new()
            })
        }
    }

    /// The policy reacts only to observed events: an observed fill report
    /// refills (one request priced on the row), an unobserved one does not;
    /// rows sum to zero and a row whose law is Unknown is marked, not zero.
    #[test]
    fn the_reference_policy_reacts_only_to_observed_events() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut start = base();
        start.core.orders[0] = Some(order(1, 100, 1));
        for observed in [true, false] {
            let law = Law(Box::new(move |state: &ModelState| {
                if state.core.pending[0].is_some() {
                    return Err("Unknown: no command law in this test".into());
                }
                Ok(if state.core.orders[0].is_some() && state.core.inventory == 0 {
                    vec![PredictedEvent { rate: 2.0, marks: vec![mark(1.0, execution(0, 100, 1).to_vec(), observed)] }]
                } else {
                    Vec::new()
                })
            }));
            let mut representatives = Representatives::default();
            representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Refill, &economics, None, &mut usize::MAX.clone()).unwrap();
            let refilled = representatives.leaves.iter().any(|leaf| state_of(leaf).core.pending[0].is_some());
            assert_eq!(refilled, observed);
            assert_eq!(rows.components[0].resources[REQUESTS].upper, if observed { 2.0 } else { 0.0 });
            if observed {
                let pending = representatives.leaves.iter().position(|leaf| state_of(leaf).core.pending[0].is_some()).unwrap();
                assert!(matches!(rows.status[pending], RowStatus::Missing(_)));
                assert_eq!(rows.diagonal[pending], 0.0);
            }
            rows.validate().unwrap();
        }
    }

    fn poisson_at_least(mean: f64, k: u64) -> f64 {
        let mut term = (-mean).exp();
        let mut below = 0.0;
        for n in 0..k {
            below += term;
            term *= mean / (n + 1) as f64;
        }
        1.0 - below
    }

    /// §8: a queue belief mixing A = 0 and A = 20 equally, Poisson(5)
    /// service: the first lot fills with ½(1 − e⁻⁵) + ½P(V ≥ 21) ≈ .4966,
    /// not the .0137 of the mean A = 10.
    #[test]
    fn a_mixed_queue_belief_is_not_read_at_its_mean() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let law = Law(Box::new(|state: &ModelState| Ok(match state.core.orders[0] {
            Some(working) => {
                let fill = poisson_at_least(5.0, working.ahead + 1);
                vec![PredictedEvent { rate: 1.0, marks: vec![
                    // Service through the queue ahead to the first lot.
                    mark(fill, vec![
                        Change::Serve { side: 0, price_ticks: 100, lots: working.ahead + 1 }, Change::Report { side: 0 },
                    ], true),
                    mark(1.0 - fill, Vec::new(), false),
                ] }]
            }
            None => Vec::new(),
        })));
        let mut representatives = Representatives::default();
        for ahead in [0, 20] {
            let mut state = base();
            state.core.orders[0] = Some(joint_fill::Order { ahead, ..order(1, 100, 1) });
            representatives.add_exposure(state, 0.5, 1).unwrap();
        }
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        let filled = representatives.leaves.iter().position(|leaf| state_of(leaf).core.inventory == 1).unwrap();
        let rate = successor_mass(&rows, 0, filled);
        let exact = 0.5 * poisson_at_least(5.0, 1) + 0.5 * poisson_at_least(5.0, 21);
        assert!((rate - exact).abs() < 1e-15, "{rate} {exact}");
        assert!((rate - 0.4966).abs() < 5e-5);
        assert!((poisson_at_least(5.0, 11) - 0.0137).abs() < 5e-5);
        assert_eq!(representatives.leaves[filled].points().len(), 1);
        // Its one point never leaves: the long-run weight is its entry flux
        // over the start leaf's departure, φ/Q = 1.
        assert!((representatives.leaves[filled].points()[0].1 - 1.0).abs() < 1e-15);
    }

    /// A reached leaf's row weights its points by their stay, entry
    /// probability φ/Q times mean stay 1/q in the long run (§4.2: stay
    /// time, not event counts). Arrivals 1
    /// and 3 into points leaving at 2 and 6 stay ½ and ½: the aggregated
    /// exit is (½·2 + ½·6)/1 = 4 (= total inflow over total occupation), not
    /// the flux-weighted (1·2 + 3·6)/4 = 5. With arrivals 1 and 1 leaving at
    /// 10 and 0.1 the exit is (0.1·10 + 10·0.1)/10.1 ≈ 0.198, not 5.05.
    #[test]
    fn reached_leaves_weight_points_by_their_stay() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        for (arrivals, exits, expected) in [([1.0, 3.0], [2.0, 6.0], 4.0), ([1.0, 1.0], [10.0, 0.1], 2.0 / 10.1)] {
            let exit = move |rate: f64| PredictedEvent { rate, marks: vec![JointMark {
                probability: 1.0, changes: Vec::new(), condition: 1, phase: None, observed: true,
            }] };
            let law = Law(Box::new(move |state: &ModelState| {
                let bid = state.core.economic_bbo_atoms.unwrap()[0];
                Ok(match (state.core.market, state.core.inventory, bid) {
                    (0, 0, _) => vec![
                        PredictedEvent { rate: arrivals[0], marks: vec![mark(1.0, execution(0, 100, 1).to_vec(), true)] },
                        PredictedEvent { rate: arrivals[1], marks: vec![mark(1.0, vec![
                            Change::Serve { side: 0, price_ticks: 100, lots: 1 }, Change::Report { side: 0 },
                            Change::EconomicBbo(Some([101, 102])),
                        ], true)] },
                    ],
                    (0, 1, 100) => vec![exit(exits[0])],
                    (0, 1, 101) => vec![exit(exits[1])],
                    _ => Vec::new(),
                })
            }));
            let mut representatives = Representatives::default();
            let mut start = base();
            start.core.orders[0] = Some(order(1, 100, 1));
            representatives.add_exposure(start, 1.0, 1).unwrap();
            let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
            let reached = representatives.leaves.iter()
                .position(|leaf| leaf.exposure.is_empty() && leaf.class.condition == 0).unwrap();
            let after = representatives.leaves.iter().position(|leaf| leaf.class.condition == 1).unwrap();
            let weights: Vec<f64> = representatives.leaves[reached].points().iter().map(|(_, weight)| *weight).collect();
            // Long run: φ/(Q q), Q the start leaf's departure (both arrivals
            // come from it), so the weights keep the ratio of φ/q.
            let parent = arrivals[0] + arrivals[1];
            let stays: Vec<f64> = arrivals.iter().zip(exits).map(|(phi, q)| phi / parent / q).collect();
            assert_eq!(weights, stays);
            assert_eq!(successor_mass(&rows, 0, reached), arrivals[0] + arrivals[1]);
            assert!((successor_mass(&rows, reached, after) - expected).abs() < 1e-12, "{}", successor_mass(&rows, reached, after));
            assert!(rows.status.iter().all(|status| *status == RowStatus::Built));
        }
    }

    /// Observation equivalence: an applied effect awaiting its receipt and
    /// a fitted command phase are latent; the view is the same.
    #[test]
    fn latent_effects_and_phases_are_not_observed() {
        let mut posted = base();
        posted.core.pending[0] = Some(joint_fill::PendingCommand {
            id: 9,
            kind: joint_fill::CommandKind::Post,
            key: OrderKey { id: 3, generation: 1 },
            replacement: Some(joint_fill::RequestedOrder { price_ticks: 99, lots: 1 }),
        });
        let mut effected = posted;
        effected.phase = [2, 0];
        // The effect applied, its receipt pending (as a cut carries it).
        effected.core.orders[0] = Some(joint_fill::Order { key: OrderKey { id: 3, generation: 1 }, price_ticks: 99, ahead: 4, remaining: 1 });
        effected.core.awaiting_receipt[0] = Some(joint_fill::AwaitingReceipt {
            outcome: joint_fill::CommandOutcome::Installed, outcome_support_ns: [0; 2],
        });
        assert!(effected.core.orders[0].is_some() && effected.core.awaiting_receipt[0].is_some());
        assert_eq!(Observable::of(&posted), Observable::of(&effected));
        // A Cancel or an Amend in flight: before its receipt the order still
        // resting and the order already removed or replaced look the same.
        let resting = joint_fill::Order { key: OrderKey { id: 5, generation: 1 }, price_ticks: 99, ahead: 2, remaining: 3 };
        for (kind, replacement, after) in [
            (joint_fill::CommandKind::Cancel, None, None),
            (
                joint_fill::CommandKind::Amend { previous_generation: 1 },
                Some(joint_fill::RequestedOrder { price_ticks: 98, lots: 3 }),
                Some(joint_fill::Order { key: OrderKey { id: 5, generation: 2 }, price_ticks: 98, ahead: 7, remaining: 3 }),
            ),
        ] {
            let mut sent = base();
            sent.core.orders[0] = Some(resting);
            sent.core.pending[0] = Some(joint_fill::PendingCommand {
                id: 11, kind, key: OrderKey { id: 5, generation: if after.is_some() { 2 } else { 1 } }, replacement,
            });
            let mut taken = sent;
            taken.phase = [1, 0];
            taken.core.orders[0] = after;
            taken.core.awaiting_receipt[0] = Some(joint_fill::AwaitingReceipt {
                outcome: if after.is_some() { joint_fill::CommandOutcome::Installed } else { joint_fill::CommandOutcome::Removed },
                outcome_support_ns: [0; 2],
            });
            assert_eq!(Observable::of(&sent), Observable::of(&taken));
        }
    }

    /// A partial fill keeps the rest of the order working, moves the
    /// inventory and prices the filled lot against X at the Maker fee:
    /// the row's profit is the rate times the execution economics.
    #[test]
    fn a_partial_fill_keeps_the_rest_working_and_prices_the_filled_lots() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut start = base();
        start.core.orders[0] = Some(order(1, 100, 2));
        let law = Law(Box::new(|state: &ModelState| Ok(match state.core.orders[0] {
            Some(working) if working.remaining == 2 => {
                vec![PredictedEvent { rate: 3.0, marks: vec![mark(1.0, execution(0, 100, 1).to_vec(), true)] }]
            }
            _ => Vec::new(),
        })));
        let mut representatives = Representatives::default();
        representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        let after = representatives.leaves.iter().position(|leaf| state_of(leaf).core.inventory == 1).unwrap();
        let successor = state_of(&representatives.leaves[after]);
        assert_eq!(successor.core.orders[0].map(|working| working.remaining), Some(1));
        assert_eq!(successor_mass(&rows, 0, after), 3.0);
        let fill = joint_fill::Fill { side: 0, key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, lots: 1 };
        let (profit, _) = economics.pricing.maker_execution(price(&start.core).unwrap(), fill).unwrap();
        let expected = profit.scale(3.0).unwrap();
        let row_profit = rows.components[0].profit;
        assert!((row_profit.midpoint() - expected.midpoint()).abs() <= 1e-12 * expected.midpoint().abs().max(1.0));
        assert_eq!(rows.components[0].resources[REQUESTS].upper, 0.0);
    }

    #[test]
    fn a_joint_fill_and_price_move_value_the_fill_at_the_closing_bbo() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut start = base();
        start.core.inventory = 1;
        start.core.economic_bbo_atoms = Some([100, 102]);
        start.core.orders[0] = Some(order(1, 100, 2));
        let mut changes = execution(0, 100, 1).to_vec();
        changes.push(Change::EconomicBbo(Some([102, 104])));
        let outcome = apply_mark(&start, &mark(1.0, changes, true), &Wait, &economics, None).unwrap();
        assert_eq!(outcome.state.core.inventory, 2);
        let fill = joint_fill::Fill { side: 0, key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, lots: 1 };
        let initial = price(&start.core).unwrap();
        let final_price = price(&outcome.state.core).unwrap();
        let (execution, _) = economics.pricing.maker_execution(final_price, fill).unwrap();
        let (inventory, _) = crate::control::reward::economic_quote_change(
            &contract, economics.pricing.quantity_atoms(1_i64).unwrap(), initial, final_price,
        ).unwrap();
        assert!((outcome.reward.profit.midpoint() - execution.add(inventory).unwrap().midpoint()).abs() < 1e-12);
    }

    /// A mark law whose probabilities do not sum to one is refused, not
    /// renormalized or completed with a self-loop.
    #[test]
    fn an_unnormalized_mark_law_is_refused() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let law = Law(Box::new(|_: &ModelState| Ok(vec![PredictedEvent {
            rate: 1.0, marks: vec![mark(0.9, vec![Change::EconomicBbo(Some([101, 102]))], true)],
        }])));
        let mut representatives = Representatives::default();
        representatives.add_exposure(base(), 1.0, 1).unwrap();
        let error = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap_err();
        assert!(error.contains("normalized"), "{error}");
    }

    /// The held position's price moves inside one leaf are real self-loops
    /// of the aggregated row: no generator entry, but their reward stays in
    /// b and their X increment on the tilt diagonal. Points (bid 100, ω 3)
    /// and (bid 101, ω 1) moving to each other at μ: diagonal tilt
    /// ¾μ − ¼μ = μ/2 ticks per second, profit ¾μ·up + ¼μ·down.
    pub(crate) fn self_loop_chain(fill_rate: f64, move_rate: f64) -> (Representatives, JointRows, Counting) {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let key = OrderKey { id: 1, generation: 1 };
        let mut low = base();
        low.core.inventory = 1;
        low.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 99, ahead: 0, remaining: 1 });
        let mut high = low;
        high.core.economic_bbo_atoms = Some([101, 102]);
        let law = Law(Box::new(move |state: &ModelState| {
            if state.core.orders[0].is_none() {
                return Ok(Vec::new());
            }
            let [bid, ask] = state.core.economic_bbo_atoms.unwrap();
            let shift = if bid == 100 { 1 } else { -1 };
            Ok(vec![
                PredictedEvent { rate: move_rate, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([bid + shift, ask + shift]))], true)] },
                PredictedEvent { rate: fill_rate, marks: vec![mark(1.0, execution(0, 99, 1).to_vec(), true)] },
            ])
        }));
        let counting = Counting::one(0, key, 1, StopRule::Horizon);
        let mut representatives = Representatives::default();
        representatives.add_exposure(low, 3.0, 1).unwrap();
        representatives.add_exposure(high, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
        (representatives, rows, counting)
    }

    #[test]
    fn real_self_loops_keep_their_reward_and_price_increment() {
        let (move_rate, fill_rate) = (2.0, 0.5);
        let (representatives, rows, _) = self_loop_chain(fill_rate, move_rate);
        assert_eq!(representatives.leaves.len(), 2);
        let tilt = rows.price_increment.as_ref().unwrap();
        assert!((tilt.diagonal[0] - move_rate / 2.0).abs() < 1e-15, "{}", tilt.diagonal[0]);
        assert_eq!(rows.column, vec![1]);
        assert!((rows.rate[0] - fill_rate).abs() < 1e-15);
        // The fill does not move X: no increment on the crossing entry.
        assert_eq!(tilt.value, vec![0.0]);
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut up = ValueVector::zero();
        let mut down = ValueVector::zero();
        let at = |bid: i64| Some(EconomicPrice::from_bbo_atoms(bid, bid + 1).unwrap());
        economics.pricing.price_move(&mut up, 1, at(100), at(101)).unwrap();
        economics.pricing.price_move(&mut down, 1, at(101), at(100)).unwrap();
        let moves = 0.75 * move_rate * up.profit.midpoint() + 0.25 * move_rate * down.profit.midpoint();
        assert!(moves > 0.0);
        // The fill's own execution profit is in b as well; remove it.
        let fill = joint_fill::Fill { side: 0, key: OrderKey { id: 1, generation: 1 }, price_ticks: 99, lots: 1 };
        let (low_fill, _) = economics.pricing.maker_execution(at(100), fill).unwrap();
        let (high_fill, _) = economics.pricing.maker_execution(at(101), fill).unwrap();
        let fills = fill_rate * (0.75 * low_fill.midpoint() + 0.25 * high_fill.midpoint());
        let profit = rows.components[0].profit.midpoint();
        assert!((profit - moves - fills).abs() <= 1e-12 * (moves.abs() + fills.abs()), "{profit} {moves} {fills}");
    }

    /// Aggregation weights are nonnegative and sum to one, and every built
    /// row is a generator row (nonnegative off-diagonal, zero row sum).
    #[test]
    fn aggregation_weights_and_rows_are_a_generator() {
        let (representatives, rows, _) = self_loop_chain(0.5, 2.0);
        for leaf in &representatives.leaves {
            let points = leaf.points();
            let total: f64 = points.iter().map(|(_, weight)| weight).sum();
            assert!(points.iter().all(|(_, weight)| *weight >= 0.0));
            assert!((points.iter().map(|(_, weight)| weight / total).sum::<f64>() - 1.0).abs() < 1e-15);
        }
        rows.validate().unwrap();
        for i in 0..rows.len() {
            let departure: f64 = rows.rate[rows.row_start[i]..rows.row_start[i + 1]].iter().sum();
            assert!(rows.rate.iter().all(|&rate| rate >= 0.0));
            assert!((rows.diagonal[i] + departure).abs() < 1e-15);
        }
    }

    /// The policy memory is the running minimum of the external lots the
    /// Trader sees at its order's price: it falls with what is displayed,
    /// never rises, ignores the latent queue position, keeps its value
    /// while a command on the order is in flight, and restarts for another
    /// generation. Two latent states with the same observations (different
    /// true lots ahead) keep the same memory and the same view.
    #[test]
    fn policy_memory_moves_only_with_observations() {
        let order = joint_fill::Order { key: OrderKey { id: 7, generation: 1 }, price_ticks: 100, ahead: 3, remaining: 2 };
        let mut state = base();
        state.core.orders[0] = Some(order);
        state.core.touch_lots = [Some(9), None];
        let mut other = state;
        other.core.orders[0] = Some(joint_fill::Order { ahead: 8, ..order });
        for core in [&mut state.core, &mut other.core] {
            let before = *core;
            Observable::observe(&before, core, 1);
        }
        assert_eq!(state.core.ahead_bound[0], Some((order.key, 9)));
        assert_eq!(Observable::of(&state), Observable::of(&other));
        // Displayed lots fall to 5, then rise to 12: the bound is 5.
        state.core.touch_lots[0] = Some(5);
        Observable::observe(&state.core.clone(), &mut state.core, 1);
        state.core.touch_lots[0] = Some(12);
        Observable::observe(&state.core.clone(), &mut state.core, 1);
        assert_eq!(Observable::of(&state).ahead_bound[0], Some(5));
        // Own unreported fills of 2 at the level: the Trader computes 12 − 2.
        state.core.touch_lots[0] = Some(4);
        state.core.unreported[0] = Some(joint_fill::Unreported { view: order, lots: 2, netted: [0; 2] });
        Observable::observe(&state.core.clone(), &mut state.core, 1);
        assert_eq!(state.core.ahead_bound[0], Some((order.key, 2)));
        state.core.unreported[0] = None;
        // A cancel in flight: the order is hidden, the bound is kept.
        state.core.pending[0] = Some(joint_fill::PendingCommand {
            id: 3, kind: joint_fill::CommandKind::Cancel, key: order.key, replacement: None,
        });
        state.core.touch_lots[0] = Some(1);
        Observable::observe(&state.core.clone(), &mut state.core, 1);
        assert_eq!(state.core.ahead_bound[0], Some((order.key, 2)));
        assert_eq!(Observable::of(&state).ahead_bound[0], None);
        // Another generation seen working: its own bound from what is shown.
        state.core.pending[0] = None;
        state.core.orders[0] = Some(joint_fill::Order { key: OrderKey { id: 7, generation: 2 }, ..order });
        state.core.touch_lots[0] = Some(6);
        Observable::observe(&state.core.clone(), &mut state.core, 1);
        assert_eq!(state.core.ahead_bound[0], Some((OrderKey { id: 7, generation: 2 }, 6)));
        // A fill of it reported (the remainder seen falls 2 → 1): reached,
        // the bound is 0 whatever is displayed after.
        let before = state.core;
        state.core.orders[0] = Some(joint_fill::Order { key: OrderKey { id: 7, generation: 2 }, remaining: 1, ..order });
        state.core.touch_lots[0] = Some(6);
        Observable::observe(&before, &mut state.core, 1);
        assert_eq!(state.core.ahead_bound[0], Some((OrderKey { id: 7, generation: 2 }, 0)));
        state.core.touch_lots[0] = Some(9);
        Observable::observe(&state.core.clone(), &mut state.core, 1);
        assert_eq!(Observable::of(&state).ahead_bound[0], Some(0));
    }

    struct EarlyCancel;
    impl ReactivePolicy for EarlyCancel {
        fn react(&self, observed: &Observable) -> Result<Vec<Change>> {
            if observed.orders[0].is_some() {
                return Err("the policy saw an order whose effect is not reported".into());
            }
            Ok(Vec::new())
        }
    }

    /// A physical effect without its receipt does not let the reference
    /// policy act early: after an observed public event the policy sees the
    /// command still in flight and no order, never the installed one.
    #[test]
    fn an_unreported_effect_triggers_no_early_reaction() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let mut effected = base();
        let key = OrderKey { id: 3, generation: 1 };
        effected.core.pending[0] = Some(joint_fill::PendingCommand {
            id: 9, kind: joint_fill::CommandKind::Post, key,
            replacement: Some(joint_fill::RequestedOrder { price_ticks: 99, lots: 1 }),
        });
        effected.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 99, ahead: 4, remaining: 1 });
        effected.core.awaiting_receipt[0] = Some(joint_fill::AwaitingReceipt {
            outcome: joint_fill::CommandOutcome::Installed, outcome_support_ns: [0; 2],
        });
        let law = Law(Box::new(|state: &ModelState| Ok(if state.core.economic_bbo_atoms == Some([100, 101]) {
            vec![PredictedEvent { rate: 1.0, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([101, 102]))], true)] }]
        } else {
            Vec::new()
        })));
        let mut representatives = Representatives::default();
        representatives.add_exposure(effected, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &EarlyCancel, &economics, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(rows.components[0].resources[REQUESTS].upper, 0.0);
        assert!(representatives.leaves.iter().all(|leaf| state_of(leaf).core.pending[0].is_some_and(|command| command.id == 9)));
    }

    /// The one constructor of row economics: the usable schedule's Maker
    /// fee, no taker for ordinary rows, the taker fee for the disposal, and
    /// the schedule's usable-until instant (None without expiry; its expiry
    /// in ns otherwise). Outside the schedule's window there is no
    /// economics at all.
    #[test]
    fn row_economics_come_from_the_usable_schedule() {
        let mut contract = test_contract();
        let model = crate::control::model::Model::test_minimal(
            "ab".repeat(32), "TEST", 0, u64::MAX, crate::control::model::Watermark { sequence: 1, chain_sha256: "cd".repeat(32) },
        ).unwrap();
        let constraints = constraints();
        let (ordinary, until) = RowEconomics::ordinary(&contract, &model, &constraints, 1, 2_000_000).unwrap();
        assert!(ordinary.pricing.taker_fee.is_none() && until.is_none() && ordinary.segment_ns == 2_000_000);
        let (disposal, _) = RowEconomics::disposal(&contract, &model, &constraints, 1, 2_000_000).unwrap();
        assert!(disposal.pricing.taker_fee.is_some());
        assert_eq!(disposal.pricing.maker_fee, ordinary.pricing.maker_fee);
        contract.fee_schedule.as_mut().unwrap().expires_ms = Some(5);
        let (_, until) = RowEconomics::ordinary(&contract, &model, &constraints, 1, 2_000_000).unwrap();
        assert_eq!(until, Some(5_000_000));
        assert!(RowEconomics::ordinary(&contract, &model, &constraints, 1, 5_000_000).is_err());
    }

    /// The reduction's size, limit and unreported execution are features:
    /// long 15 with a sell of 10 whose Cancel is in flight and a Reduce of 5,
    /// against long 15 with a sell of 5 and a Reduce of 10, both after the
    /// old sell filled 5 (position 10), differ on the reduction's lots; a
    /// market and a touch-limit reduction are different classes; an
    /// executed reduction's lots count as unreported.
    #[test]
    fn the_reduction_slot_is_resolved_by_size_limit_and_execution() {
        let reducing = |order_lots: u64, reduce_lots: u64, price_ticks: i64| -> ModelState {
            let mut state = base();
            state.core.inventory = 10;
            let key = OrderKey { id: 4, generation: 1 };
            state.core.orders[1] = (order_lots > 5).then_some(joint_fill::Order { key, price_ticks: 101, ahead: 0, remaining: order_lots - 5 });
            state.core.pending[1] = Some(joint_fill::PendingCommand { id: 5, kind: joint_fill::CommandKind::Cancel, key, replacement: None });
            state.core.reduce = Some(joint_fill::InFlightReduce {
                side: 1,
                command: joint_fill::PendingCommand {
                    id: 6, kind: joint_fill::CommandKind::Reduce, key: OrderKey { id: 6, generation: 0 },
                    replacement: Some(joint_fill::RequestedOrder { price_ticks, lots: reduce_lots }),
                },
                phase: 0,
                executed: None,
            });
            state
        };
        let (small, large) = (reducing(10, 5, 100), reducing(5, 10, 100));
        let (a, b) = (features(&small, 1).unwrap(), features(&large, 1).unwrap());
        assert_eq!((a[axis::REDUCE_LOTS], b[axis::REDUCE_LOTS]), (5.0, 10.0));
        assert_eq!(a[axis::REDUCE_LIMIT], 0.0);
        let market = reducing(5, 10, 0);
        assert_ne!(ClassKey::of(&market), ClassKey::of(&large));
        let mut executed = large;
        executed.core.reduce = executed.core.reduce.map(|reduce| joint_fill::InFlightReduce { executed: Some(7), ..reduce });
        assert_eq!(features(&executed, 1).unwrap()[axis::UNREPORTED], 7.0);
        assert_ne!(ClassKey::of(&executed), ClassKey::of(&large));
    }

    /// The observable ahead bound is a numeric feature of the class: two
    /// states differing only in its value share the class and the coarse
    /// leaf, and a split on its axis separates them (no class per value).
    #[test]
    fn the_ahead_bound_splits_inside_its_class() {
        let mut low = base();
        let working = order(1, 100, 1);
        low.core.orders[0] = Some(working);
        low.core.ahead_bound[0] = Some((working.key, 2));
        let mut high = low;
        high.core.ahead_bound[0] = Some((working.key, 9));
        assert_eq!(ClassKey::of(&low), ClassKey::of(&high));
        assert_eq!(features(&low, 1).unwrap()[axis::AHEAD_BOUND[0]], 2.0);
        assert_eq!(features(&high, 1).unwrap()[axis::AHEAD_BOUND[0]], 9.0);
        let mut representatives = Representatives::default();
        representatives.add_exposure(low, 1.0, 1).unwrap();
        representatives.add_exposure(high, 1.0, 1).unwrap();
        assert_eq!(representatives.leaves.len(), 1);
        representatives.split(0, axis::AHEAD_BOUND[0], 9.0, 1).unwrap();
        assert_eq!(representatives.leaves.len(), 2);
        // Another generation's memory is no bound of this order, and a
        // working order without a bound is another class than one whose
        // bound is 0 (it is at the head as far as the Trader knows).
        let mut stale = low;
        stale.core.ahead_bound[0] = Some((OrderKey { id: 1, generation: 2 }, 0));
        let mut head = low;
        head.core.ahead_bound[0] = Some((working.key, 0));
        assert_eq!(features(&stale, 1).unwrap()[axis::AHEAD_BOUND[0]], features(&head, 1).unwrap()[axis::AHEAD_BOUND[0]]);
        assert_ne!(ClassKey::of(&stale), ClassKey::of(&head));
        assert!(ClassKey::of(&head).duties[0].bounded && !ClassKey::of(&stale).duties[0].bounded);
    }

    /// Over a horizon s a reached point weighs its occupation entered from
    /// its parent (departure Q = 2): arrivals 1 and 1 into points leaving at
    /// 10 and never give the exit 10·w₀/(w₀ + w₁) with the closed forms
    /// below, both points kept. Without a horizon the long-run limit leaves
    /// only the point that never leaves: exit 0.
    #[test]
    fn a_horizon_keeps_every_reached_point_in_the_stay_weights() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let law = Law(Box::new(|state: &ModelState| {
            let bid = state.core.economic_bbo_atoms.unwrap()[0];
            Ok(match (state.core.market, state.core.inventory, bid) {
                (0, 0, _) => vec![
                    PredictedEvent { rate: 1.0, marks: vec![mark(1.0, execution(0, 100, 1).to_vec(), true)] },
                    PredictedEvent { rate: 1.0, marks: vec![mark(1.0, vec![
                        Change::Serve { side: 0, price_ticks: 100, lots: 1 }, Change::Report { side: 0 },
                        Change::EconomicBbo(Some([101, 102])),
                    ], true)] },
                ],
                (0, 1, 100) => vec![PredictedEvent { rate: 10.0, marks: vec![JointMark {
                    probability: 1.0, changes: Vec::new(), condition: 1, phase: None, observed: true,
                }] }],
                _ => Vec::new(),
            })
        }));
        for horizon in [Some(0.5), None] {
            let mut representatives = Representatives { horizon_seconds: horizon, ..Representatives::default() };
            let mut start = base();
            start.core.orders[0] = Some(order(1, 100, 1));
            representatives.add_exposure(start, 1.0, 1).unwrap();
            let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
            let reached = representatives.leaves.iter()
                .position(|leaf| leaf.exposure.is_empty() && leaf.class.condition == 0).unwrap();
            let after = representatives.leaves.iter().position(|leaf| leaf.class.condition == 1).unwrap();
            let exit = successor_mass(&rows, reached, after);
            match horizon {
                Some(s) => {
                    // Entered from the start leaf (Q = 2) at an Exp(Q) time:
                    // w = [(1 − e^{−Qs})/Q − (e^{−qs} − e^{−Qs})/(Q − q)]/q,
                    // and (Qs − 1 + e^{−Qs})/Q² for the point that never leaves.
                    let big = 2.0_f64;
                    let entry = (1.0 - (-big * s).exp()) / big;
                    let w0 = (entry - ((-10.0 * s).exp() - (-big * s).exp()) / (big - 10.0)) / 10.0;
                    let w1 = (big * s - 1.0 + (-big * s).exp()) / (big * big);
                    assert!((exit - 10.0 * w0 / (w0 + w1)).abs() < 1e-12, "{exit}");
                    assert_eq!(representatives.leaves[reached].points().len(), 2);
                }
                None => assert_eq!(exit, 0.0),
            }
        }
    }

    /// The stopping set is public: a print or a touch shift stops the
    /// count; an own order's effect that moves the best does not.
    #[test]
    fn an_own_effect_is_not_a_public_touch_move() {
        let stop = StopRule::FirstPrintOrShift;
        assert!(stop.stops(&mark(1.0, vec![Change::EconomicBbo(Some([101, 102]))], true)));
        assert!(stop.stops(&mark(1.0, vec![
            Change::Serve { side: 0, price_ticks: 100, lots: 1 }, Change::EconomicBbo(Some([100, 101])),
        ], true)));
        assert!(!stop.stops(&mark(1.0, vec![
            Change::EconomicBbo(Some([100, 101])),
            Change::Resolve { side: 0, command: 9, effect: joint_fill::Effect::Cancel },
        ], true)));
        assert!(!StopRule::Horizon.stops(&mark(1.0, vec![Change::EconomicBbo(Some([101, 102]))], true)));
    }

    /// The entered occupation against a direct quadrature of
    /// ∫_0^s e^{−Qt}(1 − e^{−q(s−t)})/q dt, at q ≠ Q, q = Q, q = 0 and a
    /// parent that never leaves (Q = 0).
    #[test]
    fn entered_stay_is_the_occupation_integral() {
        let s = 0.5;
        let quadrature = |q: f64, big: f64| -> f64 {
            let steps = 20_000;
            let h = s / steps as f64;
            (0..=steps).map(|k| {
                let t = k as f64 * h;
                let weight = if k == 0 || k == steps { 1.0 } else if k % 2 == 1 { 4.0 } else { 2.0 };
                let stay = if q == 0.0 { s - t } else { (1.0 - (-q * (s - t)).exp()) / q };
                weight * (-big * t).exp() * stay
            }).sum::<f64>() * h / 3.0
        };
        for (q, big) in [(10.0, 2.0), (2.0, 2.0), (0.0, 2.0), (0.7, 3.0), (0.7, 0.0), (0.0, 0.0)] {
            let closed = entered_stay(q, big, s).unwrap();
            assert!((closed - quadrature(q, big)).abs() < 1e-10, "{q} {big} {closed} {}", quadrature(q, big));
        }
        // A parent that never leaves: entries spread evenly over the horizon.
        assert!((entered_stay(4.0, 0.0, s).unwrap() - (s - (1.0 - (-2.0f64).exp()) / 4.0) / 4.0).abs() < 1e-15);
        // A fast point entered from a slow parent over a long horizon:
        // (q − Q)s far past the exponent range. The quotient uses the
        // smaller rate's exponent, so the weight is 1/(Qq) and never a
        // swallowed overflow.
        for (q, big, horizon) in [(10.0, 2.0, 89.0), (10.0, 2.0, 3600.0)] {
            assert!((entered_stay(q, big, horizon).unwrap() - 0.05).abs() < 1e-12);
        }
        let fast = entered_stay(1000.0, 1.0, 1.0).unwrap();
        let exact = ((1.0 - (-1.0f64).exp()) - ((-1000.0f64).exp() - (-1.0f64).exp()) / (1.0 - 1000.0)) / 1000.0;
        assert!((fast - exact).abs() < 1e-15 && (fast - 6.3175e-4).abs() < 1e-8, "{fast}");
        assert!(entered_stay(f64::NAN, 1.0, 1.0).is_err() && entered_stay(1.0, 1.0, 0.0).is_err());
    }

    /// The stay weights do not depend on the time unit: the reached leaf of
    /// two points (leaving at 10/s and never, the first with an extra 5/s
    /// self-loop that leaves its state unchanged) has the same exit whether
    /// rates are per second over a 0.5 s horizon or per millisecond over
    /// 500 ms. The unchanged self-loop is neither a departure nor an arrival.
    #[test]
    fn stay_weights_do_not_depend_on_the_time_unit() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let exit = |unit: f64, horizon: f64| -> (f64, usize) {
            let law = Law(Box::new(move |state: &ModelState| {
                let bid = state.core.economic_bbo_atoms.unwrap()[0];
                Ok(match (state.core.market, state.core.inventory, bid) {
                    (0, 0, _) => vec![
                        PredictedEvent { rate: unit, marks: vec![mark(1.0, execution(0, 100, 1).to_vec(), true)] },
                        PredictedEvent { rate: unit, marks: vec![mark(1.0, vec![
                            Change::Serve { side: 0, price_ticks: 100, lots: 1 }, Change::Report { side: 0 },
                            Change::EconomicBbo(Some([101, 102])),
                        ], true)] },
                    ],
                    (0, 1, 100) => vec![
                        PredictedEvent { rate: 10.0 * unit, marks: vec![JointMark {
                            probability: 1.0, changes: Vec::new(), condition: 1, phase: None, observed: true,
                        }] },
                        PredictedEvent { rate: 5.0 * unit, marks: vec![mark(1.0, Vec::new(), false)] },
                    ],
                    _ => Vec::new(),
                })
            }));
            let mut representatives = Representatives { horizon_seconds: Some(horizon), ..Representatives::default() };
            let mut start = base();
            start.core.orders[0] = Some(order(1, 100, 1));
            representatives.add_exposure(start, 1.0, 1).unwrap();
            let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
            let reached = representatives.leaves.iter()
                .position(|leaf| leaf.exposure.is_empty() && leaf.class.condition == 0).unwrap();
            let after = representatives.leaves.iter().position(|leaf| leaf.class.condition == 1).unwrap();
            (successor_mass(&rows, reached, after), representatives.leaves[reached].arrivals.len())
        };
        let (per_second, points) = exit(1.0, 0.5);
        let (per_millisecond, _) = exit(1e-3, 500.0);
        assert_eq!(points, 2);
        assert!((per_millisecond * 1e3 - per_second).abs() < 1e-9 * per_second, "{per_second} {per_millisecond}");
        // The absolute exit: an unchanged self-loop counted as an arrival
        // would move it (independently computed 2.27544/s).
        assert!((per_second - 2.27544).abs() < 1e-5, "{per_second}");
    }

    /// A fill during an Amend in flight nets the new requested size
    /// physically at once, but the Trader learns it only from the report:
    /// until then its view is unchanged (the requested size it sent, the
    /// position before), and after the report it sees the netted size.
    #[test]
    fn a_fill_under_an_amend_in_flight_is_unseen_until_its_report() {
        let mut state = base();
        let old = joint_fill::Order { key: OrderKey { id: 1, generation: 1 }, price_ticks: 100, ahead: 0, remaining: 3 };
        state.core.orders[0] = Some(old);
        state.core.pending[0] = Some(joint_fill::PendingCommand {
            id: 7,
            kind: joint_fill::CommandKind::Amend { previous_generation: 1 },
            key: OrderKey { id: 1, generation: 2 },
            replacement: Some(joint_fill::RequestedOrder { price_ticks: 100, lots: 3 }),
        });
        let before = Observable::of(&state);
        let fill = state.core.apply_change([0; 2], Change::Serve { side: 0, price_ticks: 100, lots: 1 }).unwrap().unwrap();
        assert_eq!(fill.lots, 1);
        assert_eq!(state.core.pending[0].unwrap().replacement.unwrap().lots, 2);
        assert_eq!(Observable::of(&state), before);
        state.core.apply_change([0; 2], Change::Report { side: 0 }).unwrap();
        let after = Observable::of(&state);
        assert_eq!(after.in_flight[0].unwrap().replacement.unwrap().lots, 2);
        assert_eq!(after.inventory, before.inventory + 1);
    }
}
