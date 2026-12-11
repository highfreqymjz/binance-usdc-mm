//! Shared sparse joint generator (final design §3, §4.2–4.3, §5.4; #407 A1).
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
//! Funded rows use g = ln(1 + ΔW/W) for the complete self-financing
//! event. Risk, request counts and capital time remain ledger diagnostics.
//! Statistical counting rows carry cash and fill functionals.
//! A real self-loop (a successor equal to
//! its state) keeps its reward and price increment; the generator has no
//! virtual self-loops. A row whose event law or successor cannot be read is
//! marked Missing, never filled with zeros or a self-loop; rows the
//! resources leave unexpanded are Unbuilt, their values Unknown. No
//! probability mass is dropped, no state aggregated, no path history
//! expanded.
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

/// Exact key of a strictly positive, outward-rounded wealth enclosure in
/// settlement currency. Positive binary64 bit order is numeric order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub(crate) struct WealthKey([u64; 2]);

impl<'de> serde::Deserialize<'de> for WealthKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let bits = <[u64; 2] as serde::Deserialize>::deserialize(deserializer)?;
        Self::new(Self(bits).interval()).map_err(serde::de::Error::custom)
    }
}

impl WealthKey {
    pub(crate) const UNIT: Self = Self([1.0_f64.to_bits(); 2]);

    pub(crate) fn new(wealth: Interval) -> Result<Self> {
        wealth.validate()?;
        if wealth.lower <= 0.0 {
            return Err(super::super::reward::nonpositive_wealth_reason(wealth).into());
        }
        Ok(Self([wealth.lower.to_bits(), wealth.upper.to_bits()]))
    }

    pub(crate) fn interval(self) -> Interval {
        let [lower, upper] = self.0.map(f64::from_bits);
        Interval { lower, upper }
    }
}

/// The model state of a canonical row: the private and public
/// coordinates of `joint_fill::State` with absolute time, cumulative fills
/// and accrued cash removed (they are not state axes), the phase of each
/// side's command clock (finite phase approximation of its answer law,
/// supplied by the event law), the wealth enclosure and the Funding
/// cursor. Forecasts that do not value wealth strip its axis.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelState {
    pub core: State,
    pub phase: [u8; 2],
    pub wealth: Option<WealthKey>,
    pub funding_cursor: usize,
}

/// Coordinates read by the frozen physical event law. Funding moves
/// between calendar segments and does not change the event prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalState {
    core: State,
    phase: [u8; 2],
}

impl PhysicalState {
    fn of(state: &ModelState) -> Self {
        Self { core: state.core, phase: state.phase }
    }

    fn prediction_state(self) -> ModelState {
        ModelState { core: self.core, phase: self.phase, wealth: None, funding_cursor: 0 }
    }
}

impl ModelState {
    /// The canonical physical identity used by event prediction. Wealth and
    /// the Funding cursor live in the value coordinate and never affect this
    /// key.
    fn physical_state(self, anchors: &[OrderKey]) -> PhysicalState {
        PhysicalState {
            core: canonical_generations(self.core, anchors),
            phase: self.phase,
        }
    }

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
    /// Reuse a prediction across wealth coordinates only for laws that
    /// read the physical state alone.
    fn wealth_independent(&self) -> bool {
        false
    }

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

    fn reuse_wealth_domains(&self) -> bool {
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

/// One row of the canonical generator: a canonical model state (its order
/// generations renamed with the representation's anchors,
/// `Representatives::key`), its class, and its conditional exposure weight
/// ω (seconds or a declared target distribution; zero for a state only
/// reached from others). The row is that state's own events, built once
/// (final design: the canonical sparse Markov reward process); no stay
/// weight, arrival flux or aggregation enters it.
#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub class: ClassKey,
    pub state: ModelState,
    pub exposure: f64,
}

/// The canonical representation: value coordinates are indexed within
/// each physical state. Physical states are identified exactly after
/// generation renaming (`canonical_generations`) with the anchors the
/// generator compares from outside the state (a counting extension's
/// target generations, `identity_anchors`), so renamed states with the
/// same transitions, rewards, observations and counts are one row and a
/// counted target keeps its identity.
#[derive(Clone, Debug, Default)]
pub(crate) struct Representatives {
    pub nodes: Vec<Node>,
    by_physical: BTreeMap<PhysicalState, BTreeMap<ValueCoordinate, usize>>,
    anchors: Vec<OrderKey>,
    pub(crate) reuse_funding_domains: bool,
    wealth_cell_log_width: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct ValueCoordinate {
    funding_cursor: usize,
    wealth: Option<WealthKey>,
}

impl Representatives {
    /// Physical-state groups (one per physical state and Funding cursor)
    /// and wealth-coordinate rows.
    pub(crate) fn counts(&self) -> (usize, usize) {
        let groups = self.by_physical.values()
            .map(|coordinates| coordinates.keys().map(|value| value.funding_cursor).collect::<std::collections::BTreeSet<_>>().len())
            .sum();
        let wealth_nodes = self.nodes.iter().filter(|node| node.state.wealth.is_some()).count();
        (groups, wealth_nodes)
    }

    /// The representation of a counting extension's rows: its targets'
    /// generations are anchors of the canonical identity.
    pub(crate) fn counting(counting: Counting) -> Self {
        Self { anchors: identity_anchors(Some(counting)), ..Self::default() }
    }

    fn coordinates(&self, state: &ModelState) -> (PhysicalState, ValueCoordinate) {
        let physical = state.physical_state(&self.anchors);
        let value = ValueCoordinate { funding_cursor: state.funding_cursor, wealth: state.wealth };
        (physical, value)
    }

    /// The row of `state`, if it is one.
    pub(crate) fn index(&self, state: &ModelState) -> Option<usize> {
        let (physical, value) = self.coordinates(state);
        self.by_physical.get(&physical)?.get(&value).copied()
    }

    pub(crate) fn enclosing_index(&self, state: &ModelState) -> Option<usize> {
        let (physical, value) = self.coordinates(state);
        let wealth = value.wealth?.interval();
        let first = ValueCoordinate { wealth: None, ..value };
        self.by_physical.get(&physical)?.range(first..)
            .take_while(|(coordinate, _)| coordinate.funding_cursor == value.funding_cursor)
            .filter_map(|(coordinate, &row)| Some((coordinate.wealth?.interval(), row)))
            .filter(|(domain, _)| domain.lower <= wealth.lower && domain.upper >= wealth.upper)
            .min_by(|(a, _), (b, _)| a.width().total_cmp(&b.width()))
            .map(|(_, row)| row)
    }

    pub(crate) fn wealth_value_residual(
        &self, state: &ModelState, values: &[f64], available: &[bool], reference: f64,
    ) -> Result<Option<f64>> {
        if values.len() != available.len() {
            return Err("wealth value and availability vectors have different lengths".into());
        }
        let Some(query) = state.wealth.map(|wealth| wealth.interval()) else { return Ok(Some(0.0)) };
        let (physical, coordinate) = self.coordinates(state);
        let Some(domains) = self.by_physical.get(&physical) else { return Ok(None) };
        let first = ValueCoordinate { wealth: None, ..coordinate };
        let mut residual = 0.0_f64;
        let mut covered = query.lower;
        for (&value_coordinate, &row) in domains.range(first..)
            .take_while(|(value_coordinate, _)| value_coordinate.funding_cursor == coordinate.funding_cursor)
        {
            let Some(domain) = value_coordinate.wealth.map(|wealth| wealth.interval()) else { continue };
            if domain.lower > query.upper { break; }
            if domain.upper < query.lower { continue; }
            // A distant cell must not certify a gap in the queried wealth
            // domain. `covered` is the end of the contiguous union starting
            // at query.lower, not the largest endpoint seen so far.
            if domain.lower > covered {
                return Ok(None);
            }
            let Some(&row_available) = available.get(row) else {
                return Err("wealth availability row is outside the value vector".into());
            };
            if !row_available {
                continue;
            }
            let Some(value) = values.get(row) else { return Err("wealth value row is outside the value vector".into()) };
            let delta = Interval::point(*value).sub(Interval::point(reference))?;
            residual = residual.max(delta.lower.abs().max(delta.upper.abs()));
            covered = covered.max(domain.upper.min(query.upper));
        }
        if covered < query.upper {
            return Ok(None);
        }
        Ok(Some(residual))
    }

    pub(crate) fn funding_index(&self, state: &ModelState) -> Option<usize> {
        self.index(state).or_else(|| {
            if self.reuse_funding_domains { self.enclosing_index(state) } else { None }
        })
    }

    fn coalesce_pending_wealth(
        &mut self, state: &ModelState, expanded: &[bool], work: &mut dyn SolverWork,
    ) -> Result<Option<usize>> {
        let Some(width_limit) = self.wealth_cell_log_width else { return Ok(None) };
        if let Some(index) = self.index(state).or_else(|| self.enclosing_index(state)) {
            return Ok(Some(index));
        }
        let (physical, coordinate) = self.coordinates(state);
        let Some(wanted) = coordinate.wealth.map(|wealth| wealth.interval()) else { return Ok(None) };
        let Some(domains) = self.by_physical.get(&physical) else { return Ok(None) };
        let first = ValueCoordinate { wealth: None, ..coordinate };
        let mut best: Option<(f64, ValueCoordinate, usize, Interval)> = None;
        for (&candidate, &row) in domains.range(first..)
            .take_while(|(candidate, _)| candidate.funding_cursor == coordinate.funding_cursor)
        {
            work.charge(1)?;
            if expanded.get(row).copied().unwrap_or(false) { continue; }
            let Some(current) = candidate.wealth.map(|wealth| wealth.interval()) else { continue };
            let hull = current.hull(wanted);
            let log_width = Interval::point(hull.upper).ln_positive()?
                .sub(Interval::point(hull.lower).ln_positive()?)?.upper;
            if log_width > width_limit { continue; }
            if best.as_ref().is_none_or(|(smallest, ..)| log_width < *smallest) {
                best = Some((log_width, candidate, row, hull));
            }
        }
        let Some((_, old_coordinate, row, hull)) = best else { return Ok(None) };
        let widened = ValueCoordinate { wealth: Some(WealthKey::new(hull)?), ..old_coordinate };
        if widened == old_coordinate { return Ok(Some(row)); }
        if self.by_physical.get(&physical).is_some_and(|domains| domains.contains_key(&widened)) {
            return Err("pending wealth cell collided with an existing domain".into());
        }
        work.reserve_memory(std::mem::size_of::<(ValueCoordinate, usize)>())?;
        let coordinates = self.by_physical.get_mut(&physical).ok_or("missing physical wealth domains")?;
        if coordinates.remove(&old_coordinate) != Some(row) {
            return Err("pending wealth cell index changed during coalescing".into());
        }
        coordinates.insert(widened, row);
        self.nodes[row].state.wealth = widened.wealth;
        Ok(Some(row))
    }

    /// The row of `state`, a new one when it is none yet, admitted against
    /// the resources first: past them the refusal is the error (the build
    /// keeps the rows not expanded as unbuilt responsibilities, their
    /// values Unknown; nothing falls back to another representation).
    pub(crate) fn admit(&mut self, state: &ModelState, work: &mut dyn SolverWork) -> Result<usize> {
        self.register(state, Some((work, false)))
    }

    /// `None` consumes a destination slot already reserved by the caller.
    fn register(&mut self, state: &ModelState, admission: Option<(&mut dyn SolverWork, bool)>) -> Result<usize> {
        let (physical, value) = self.coordinates(state);
        let coordinates = self.by_physical.get(&physical);
        if let Some(&index) = coordinates.and_then(|coordinates| coordinates.get(&value)) {
            return Ok(index);
        }
        let mut bytes = std::mem::size_of::<Node>() + std::mem::size_of::<(ValueCoordinate, usize)>()
            + std::mem::size_of::<Option<Interval>>();
        if coordinates.is_none() {
            bytes += std::mem::size_of::<(PhysicalState, BTreeMap<ValueCoordinate, usize>)>();
        }
        if let Some((work, finishing)) = admission {
            if finishing {
                work.reserve_memory(bytes)?;
            } else {
                work.reserve(bytes)?;
            }
        }
        let index = self.nodes.len();
        if index >= STOPPED {
            return Err("generator row count overflow".into());
        }
        let state = ModelState { core: physical.core, phase: physical.phase, ..*state };
        self.nodes.push(Node { class: ClassKey::of(&state), state, exposure: 0.0 });
        self.by_physical.entry(physical).or_default().insert(value, index);
        Ok(index)
    }

    fn reserve_final_destination(work: &mut dyn SolverWork) -> Result<()> {
        work.reserve_memory(std::mem::size_of::<Node>() + std::mem::size_of::<(ValueCoordinate, usize)>()
            + std::mem::size_of::<Option<Interval>>()
            + std::mem::size_of::<(PhysicalState, BTreeMap<ValueCoordinate, usize>)>())
    }

    /// Add one conditional exposure point with weight ω > 0 to its row
    /// (opened if needed). The same state twice adds its weights.
    pub(crate) fn add_exposure(&mut self, state: ModelState, weight: f64, work: &mut dyn SolverWork) -> Result<usize> {
        if !(weight.is_finite() && weight > 0.0) {
            return Err("generator exposure weight must be positive and finite".into());
        }
        let mut normalized = ModelState::normalized_counts(state.core, state.phase, state.core.fills.map(Some));
        normalized.wealth = state.wealth;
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

    /// Partition release exposure within each physical state and calendar
    /// phase. A cell carries the entire wealth hull, so closing capital,
    /// log reward and terminal liabilities must all certify that hull.
    pub(crate) fn add_wealth_exposure(
        &mut self, points: &[(ModelState, f64)], log_width: f64, work: &mut dyn SolverWork,
    ) -> Result<()> {
        if !(log_width.is_finite() && log_width > 0.0) {
            return Err("invalid wealth-cell log width".into());
        }
        self.wealth_cell_log_width = Some(log_width);
        let refused = work.refusals();
        let mut order = Vec::new();
        let admitted = reserve_solver_items::<usize>(work, points.len())
            .and_then(|()| order.try_reserve_exact(points.len()).map_err(|_| {
                crate::control::inventory::allocation_refused(work, "solver resource exhausted: wealth exposure order")
            }));
        match admitted {
            Ok(()) => {}
            Err(_) if work.refused_since(refused) => {
                work.recovered();
                return points.iter().try_for_each(|&(state, weight)| self.add_exposure(state, weight, work).map(|_| ()));
            }
            Err(error) => return Err(error),
        }
        order.extend(0..points.len());
        order.sort_unstable_by_key(|&index| self.coordinates(&points[index].0));
        let mut cells = Vec::new();
        reserve_solver_items::<(ModelState, f64)>(work, points.len())?;
        cells.try_reserve_exact(points.len()).map_err(|_| {
            crate::control::inventory::allocation_refused(work, "solver resource exhausted: wealth exposure cells")
        })?;
        let mut pending: Option<(ModelState, f64)> = None;
        for index in order {
            let (state, weight) = points[index];
            if !(weight.is_finite() && weight > 0.0) {
                return Err("generator exposure weight must be positive and finite".into());
            }
            if let Some((cell, total)) = pending.as_mut() {
                let (cell_physical, cell_coordinate) = self.coordinates(cell);
                let (physical, coordinate) = self.coordinates(&state);
                if physical == cell_physical && coordinate.funding_cursor == cell_coordinate.funding_cursor
                    && let (Some(a), Some(b)) = (cell.wealth, state.wealth)
                {
                    let hull = a.interval().hull(b.interval());
                    let log_span = Interval::point(hull.upper).ln_positive()?.sub(Interval::point(hull.lower).ln_positive()?)?;
                    if hull == a.interval() || log_span.upper <= log_width {
                        cell.wealth = Some(WealthKey::new(hull)?);
                        *total += weight;
                        if !total.is_finite() { return Err("generator exposure weight overflow".into()); }
                        continue;
                    }
                }
            }
            if let Some((cell, total)) = pending.replace((state, weight)) {
                cells.push((cell, total));
            }
        }
        if let Some((cell, total)) = pending {
            cells.push((cell, total));
        }
        let mut admitted = Vec::<usize>::new();
        reserve_solver_items::<usize>(work, cells.len())?;
        admitted.try_reserve_exact(cells.len()).map_err(|_| {
            crate::control::inventory::allocation_refused(work, "solver resource exhausted: wealth exposure rows")
        })?;
        for (state, weight) in cells {
            admitted.push(self.admit(&state, work)?);
            let index = *admitted.last().expect("exposure row registered");
            self.nodes[index].exposure += weight;
            if !self.nodes[index].exposure.is_finite() { return Err("generator exposure weight overflow".into()); }
        }
        Ok(())
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// Heap bytes of the representation (memory accounting of a resident
    /// release, A2/A4): Vec buffers exactly, the B-tree by its bound
    /// (`inventory::btree_heap`).
    pub(crate) fn heap_bytes(&self) -> u64 {
        use crate::control::inventory::{btree_heap, vec_heap};
        self.by_physical.values().fold(
            vec_heap(&self.nodes).saturating_add(btree_heap(&self.by_physical)).saturating_add(vec_heap(&self.anchors)),
            |bytes, coordinates| bytes.saturating_add(btree_heap(coordinates)),
        )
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
    /// A positive-rate event proves nonpositive successor wealth. The
    /// finite-valued solver must exclude this row and its predecessors.
    Ruin,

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
    /// Unmerged monetary marks for a physical-state reward build.
    reward_rows: Option<Vec<crate::control::value::reward_moments::RewardRow>>,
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
    /// A certified enclosure for an unexpanded row's value throughout the
    /// release horizon. Such rows are absorbing leaves in value projection.
    /// No enclosure means the row remains Unknown.
    pub boundary_value: Vec<Option<Interval>>,
    /// Marks whose destination could not be admitted to the CSR.
    pub frontier: Option<(usize, Vec<FrontierMark>)>,
    pub frontier_complete: bool,
    final_exit_certificate: Option<(usize, Interval)>,
    /// The counted pair (bid, ask) of each absorbing stopped row, appended
    /// after the state rows (a counting extension with an absorbing stop).
    pub stopped: Vec<[u64; 2]>,
    /// Per side s (own bids, own asks): the rows' derivatives in the
    /// private fill price tilt θ_s at the law's θ⁰ (`Counting::tilt_response`),
    /// on the same projection and integration weights as L and L¹.
    pub tilt_response: Option<[TiltCoupling; 2]>,
}

#[derive(Clone, Debug)]
pub(crate) struct FrontierMark {
    pub target: ModelState,
    pub rate: f64,
    pub cash_change: Interval,
    pub log_reward: Interval,
    components: ValueVector,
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
    x_increment: f64,
}

#[derive(Clone)]
struct PhysicalSuccessor {
    state: PhysicalState,
    reward: ValueVector,
    x_increment: f64,
    reaction_capital: Option<Result<ReactionCapital>>,
}

#[derive(Clone, Copy)]
struct ReactionCapital {
    basis: Interval,
    required: Interval,
}

/// Apply the wealth-independent part of the mark and the frozen reaction.
/// The reaction's capital requirement is certified against closing wealth
/// before this successor can be used by a value row.
fn physical_successor(
    from: &ModelState,
    mark: &JointMark,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
) -> Result<PhysicalSuccessor> {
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
                crate::control::reward::economic_quote_change(
                    economics.pricing.contract, economics.pricing.quantity_atoms(next.inventory)?, before, price(next)?,
                )?;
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
    let state = PhysicalState::of(&ModelState::normalized_counts(next, phase, counts));
    let reaction_capital = opens_order
        .then(|| reaction_capital(&state.core, economics));
    Ok(PhysicalSuccessor { state, reward, x_increment, reaction_capital })
}

fn apply_mark(
    from: &ModelState,
    mark: &JointMark,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
) -> Result<Successor> {
    let physical = physical_successor(from, mark, policy, economics, counting)?;
    value_successor(from, physical)
}

fn value_successor(
    from: &ModelState,
    PhysicalSuccessor { state: physical, reward, x_increment, reaction_capital }: PhysicalSuccessor,
) -> Result<Successor> {
    let mut state = ModelState {
        core: physical.core, phase: physical.phase, wealth: from.wealth, funding_cursor: from.funding_cursor,
    };
    state.advance_wealth(reward.profit)?;
    if let (Some(wealth), Some(capital)) = (state.wealth, reaction_capital) {
        let capital = capital?;
        if capital.required.upper > wealth.interval().sub(capital.basis)?.lower {
            return Err("Unknown: modeled margin and order fees exceed certified reaction equity".into());
        }
    }
    Ok(Successor { state, reward, x_increment })
}

/// Compute the wealth-independent terms of the closing capital constraint.
fn reaction_capital(state: &State, economics: &RowEconomics<'_>) -> Result<ReactionCapital> {
    let contract = economics.pricing.contract;
    let mark_atoms = margin_mark_atoms(state)?.ok_or("Unknown: a funded reaction lacks an Official Mark")?;
    let mark = state.official_mark_exact_atoms.map(crate::control::reward::AccountingMark::from_exact_atoms).transpose()?;
    let position = economics.pricing.quantity_atoms(state.inventory)?;
    let basis = crate::control::reward::inventory_basis(contract, position, price(state)?, mark)?;
    let required_atoms = economics.pricing.capital_atoms(state, mark_atoms, economics.segment_ns)?;
    let scale = 10_i128.checked_pow(u32::from(contract.money_decimals)).ok_or("settlement money scale overflow")?;
    let required = Interval::from_integer(required_atoms).div_positive(Interval::from_integer(scale))?;
    Ok(ReactionCapital { basis, required })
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

/// One row before CSR assembly: its entries by target row (rate, rate·ΔX),
/// the self-loop increment, the tilt response, its reward and components.
#[derive(Clone, Debug)]
struct NodeRow {
    ruin: bool,
    truncated: bool,
    frontier_complete: bool,
    frontier: Vec<FrontierMark>,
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

fn retain_frontier(
    row: &mut NodeRow, mark: FrontierMark, work: &mut dyn SolverWork,
) -> Result<bool> {
    let refused = work.refusals();
    let admitted = work.reserve_memory(std::mem::size_of::<FrontierMark>()).and_then(|()| {
        row.frontier.try_reserve(1).map_err(|_| {
            crate::control::inventory::allocation_refused(work, "solver resource exhausted: frontier marks")
        })
    });
    if let Err(error) = admitted {
        if !work.refused_since(refused) { return Err(error); }
        work.recovered();
        return Ok(false);
    }
    row.frontier.push(mark);
    Ok(true)
}

impl NodeRow {
    fn empty() -> Self {
        Self {
            ruin: false,
            truncated: false,
            frontier_complete: true,
            frontier: Vec::new(),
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
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    expanded: &[bool],
    work: &mut dyn SolverWork,
    events: &mut Vec<PredictedEvent>,
    predicted_at: &mut Option<PhysicalState>,
    physical_marks: &mut Vec<Option<PhysicalSuccessor>>,
    scratch: &mut crate::control::forecast::TiltScratch,
    final_slot: &mut bool,
    retain_rewards: bool,
) -> Result<NodeRow> {
    let mut row = NodeRow::empty();
    if counting.is_none() && (retain_rewards || state.wealth.is_some()) && policy.wealth_is_final(&state.core) {
        return Ok(row);
    }
    let physical = PhysicalState::of(state);
    let shared = law.wealth_independent();
    if !shared || *predicted_at != Some(physical) {
        *predicted_at = None;
        events.clear();
        physical_marks.clear();
        let physical_input = physical.prediction_state();
        law.predict(if shared { &physical_input } else { state }, events, work)?;
        *predicted_at = shared.then_some(physical);
    }
    if state.wealth.is_none() {
        // Non-wealth fixtures and statistical reads keep their diagnostic
        // running capital time of the state's actual orders.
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
    let reuse_domains = shared && counting.is_none() && policy.reuse_wealth_domains();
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
    // Count marks for stable cache indexing. Work and memory are admitted
    // per mark below so a refusal preserves the completed row prefix.
    let mark_work = events.iter().try_fold(0usize, |total, event| {
        total.checked_add(event.marks.len().max(1))
    }).ok_or("generator mark work overflow")?;
    // A unique mark can occupy both the ordered accumulator and final CSR.
    let entry_bytes = 2 * std::mem::size_of::<(usize, (f64, f64))>();
    let tilt_bytes = if respond { 5 * std::mem::size_of::<(usize, f64)>() } else { 0 };
    let stopped_bytes = if counting.is_some_and(|counting| counting.stop == StopRule::FirstPrintOrShift) {
        std::mem::size_of::<Option<Interval>>()
    } else {
        0
    };
    let mut reuse_marks = shared && state.wealth.is_some();
    if reuse_marks && physical_marks.len() < mark_work {
        let additional = mark_work - physical_marks.len();
        if physical_marks.capacity() < mark_work {
            let refused = work.refusals();
            let reserved = reserve_solver_items::<Option<PhysicalSuccessor>>(work, mark_work - physical_marks.capacity())
                .and_then(|()| physical_marks.try_reserve_exact(additional).map_err(|_| {
                    crate::control::inventory::allocation_refused(work, "solver resource exhausted: physical successors")
                }));
            if let Err(error) = reserved {
                if !work.refused_since(refused) {
                    return Err(error);
                }
                work.recovered();
                reuse_marks = false;
            }
        }
        if reuse_marks {
            physical_marks.resize_with(mark_work, || None);
        }
    }
    let mut mark_index = 0;
    'event_pass: for event in events.iter() {
        if !(event.rate.is_finite() && event.rate >= 0.0) {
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
            crate::control::forecast::tilt_slopes(state, &event.marks, economics.tick_atoms, scratch).map_err(response_error)?;
        }
        for (position, mark) in event.marks.iter().enumerate() {
            let slot = mark_index;
            mark_index += 1;
            if event.rate == 0.0 || mark.probability == 0.0 {
                continue;
            }
            let flux = event.rate * mark.probability;
            if flux == 0.0 {
                return Err("Unknown: positive joint mark intensity underflows".into());
            }
            let refused = work.refusals();
            if let Err(error) = work.charge(1) {
                if !work.refused_since(refused) { return Err(error); }
                row.truncated = true;
                row.frontier_complete = false;
                break 'event_pass;
            }
            let physical = if reuse_marks {
                let cached = &mut physical_marks[slot];
                if cached.is_none() {
                    *cached = Some(physical_successor(state, mark, policy, economics, counting)?);
                }
                (*cached.as_ref().expect("physical successor initialized")).clone()
            } else {
                physical_successor(state, mark, policy, economics, counting)?
            };
            if let Some(wealth) = state.wealth
                && wealth.interval().add(physical.reward.profit)?.upper <= 0.0
            {
                let mut ruined = NodeRow::empty();
                ruined.ruin = true;
                return Ok(ruined);
            }
            let required_wealth_after = if retain_rewards {
                physical.reaction_capital.clone().transpose()?
                    .map(|capital| capital.required.add(capital.basis)).transpose()?
            } else {
                None
            };
            let mut successor = value_successor(state, physical)?;
            let scored = if let Some(wealth) = state.wealth {
                crate::control::reward::log_wealth_transition(wealth.interval(), successor.reward.profit)?.1
            } else {
                successor.reward.validate()?;
                successor.reward.profit
            };
            // Disposal may normalize its continuation to a unit wealth
            // coordinate. Keep the actual post-event wealth on the frontier.
            let actual_target = successor.state;
            if counting.is_none() {
                successor.state = policy.continuation_state(successor.state);
            }
            if retain_rewards && successor.state.wealth.is_some() {
                return Err("Unknown: physical reward policy introduced a wealth coordinate".into());
            }
            let entry_bytes = entry_bytes + tilt_bytes + stopped_bytes;
            let refused = work.refusals();
            if let Err(error) = work.reserve_memory(entry_bytes) {
                if !work.refused_since(refused) { return Err(error); }
                work.recovered();
                if state.wealth.is_none() || counting.is_some() {
                    row.truncated = true;
                    row.frontier_complete = false;
                    break 'event_pass;
                }
                row.truncated = true;
                let retained = retain_frontier(&mut row, FrontierMark {
                    target: actual_target, rate: flux, cash_change: successor.reward.profit, log_reward: scored,
                    components: successor.reward.clone(),
                }, work)?;
                if !retained {
                    row.frontier_complete = false;
                    break 'event_pass;
                }
                continue;
            }
            let stopped = counting.filter(|counting| counting.stop == StopRule::FirstPrintOrShift && counting.stop.stops(mark));
            let existing = representatives.index(&successor.state).or_else(|| {
                reuse_domains.then(|| representatives.enclosing_index(&successor.state)).flatten()
            });
            let refused = work.refusals();
            let target = match (stopped, existing) {
                (Some(counting), _) => stopped_index(successor.state.counts().0, &counting)?,
                (None, Some(index)) => index,
                (None, None) if *final_slot && (retain_rewards || actual_target.wealth.is_some())
                    && policy.wealth_is_final(&actual_target.core)
                    && policy.wealth_is_final(&successor.state.core) => {
                    *final_slot = false;
                    representatives.register(&successor.state, None)?
                }
                (None, None) if row.truncated => {
                    let retained = retain_frontier(&mut row, FrontierMark {
                        target: actual_target, rate: flux, cash_change: successor.reward.profit, log_reward: scored,
                    components: successor.reward.clone(),
                    }, work)?;
                    if !retained {
                        row.frontier_complete = false;
                        break 'event_pass;
                    }
                    continue;
                }
                (None, None) => {
                    let pending = if reuse_domains && !expanded.is_empty() {
                        representatives.coalesce_pending_wealth(&successor.state, expanded, work)
                    } else {
                        Ok(None)
                    };
                    match pending.and_then(|pending| match pending {
                        Some(target) => Ok(target),
                        None => representatives.register(&successor.state, Some((work, true))),
                    }) {
                        Ok(target) => target,
                        Err(_) if state.wealth.is_some() && counting.is_none() && work.refused_since(refused) => {
                            work.recovered();
                            row.truncated = true;
                            let retained = retain_frontier(&mut row, FrontierMark {
                                target: actual_target, rate: flux, cash_change: successor.reward.profit, log_reward: scored,
                    components: successor.reward.clone(),
                            }, work)?;
                            if !retained {
                                row.frontier_complete = false;
                                break 'event_pass;
                            }
                            continue;
                        }
                        Err(error) => return Err(error),
                    }
                }
            };
            if retain_rewards && flux > 0.0 {
                use crate::control::value::reward_moments::RewardEdge;
                if !row.reward_marks.contains_key(&target) {
                    // One aggregate per successor, entry and node counted.
                    work.reserve_memory(std::mem::size_of::<(usize, RewardEdge)>().saturating_mul(2))?;
                }
                row.reward_marks.entry(target).or_insert_with(|| RewardEdge::new(target))
                    .absorb(flux, successor.reward.profit, required_wealth_after)?;
            }
            row.reward = row.reward.add(scored.scale(flux)?)?;
            row.components = row.components.add(&successor.reward.scale(Interval::point(flux))?)?;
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
                    let response = event.rate * slope[side];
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
    if row.truncated && row.frontier_complete && !row.frontier.is_empty()
        && counting.is_none() && !retain_rewards
    {
        let refused = work.refusals();
        match restore_frontier(&mut row, index, representatives, policy, reuse_domains, work) {
            Ok(()) => {}
            Err(_) if work.refused_since(refused) => work.recovered(),
            Err(error) => return Err(error),
        }
    }
    Ok(row)
}

/// A complete set of individually retained marks can rejoin the same
/// reference's graph when every successor is already represented. An
/// incomplete set stays on the frontier, with no renormalization.
fn restore_frontier(
    row: &mut NodeRow, source: usize, representatives: &Representatives,
    policy: &dyn ReactivePolicy, reuse_domains: bool, work: &mut dyn SolverWork,
) -> Result<()> {
    let destination = |mark: &FrontierMark| {
        let target = policy.continuation_state(mark.target);
        representatives.index(&target).or_else(|| {
            reuse_domains.then(|| representatives.enclosing_index(&target)).flatten()
        })
    };
    work.charge(row.frontier.len())?;
    let mut additions = 0usize;
    let mut reward = row.reward;
    let mut components = row.components.clone();
    for mark in &row.frontier {
        let Some(target) = destination(mark) else { return Ok(()) };
        if target != source && !row.entries.contains_key(&target) {
            additions += 1;
        }
        reward = reward.add(mark.log_reward.scale(mark.rate)?)?;
        components = components.add(&mark.components.scale(Interval::point(mark.rate))?)?;
    }
    if additions > 0 {
        let bytes = additions.checked_mul(2 * std::mem::size_of::<(usize, (f64, f64))>())
            .ok_or("restored frontier allocation size overflow")?;
        work.reserve_memory(bytes)?;
    }
    for mark in row.frontier.drain(..) {
        let target = destination(&mark).expect("prechecked frontier destination");
        if target != source {
            row.entries.entry(target).or_insert((0.0, 0.0)).0 += mark.rate;
        }
    }
    row.reward = reward;
    row.components = components;
    row.truncated = false;
    Ok(())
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
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    work: &mut dyn SolverWork,
) -> Result<JointRows> {
    build_rows_inner(representatives, law, policy, economics, counting, false, work)
}

/// Build cash moments from the same marked production law on physical rows.
/// Consumers must certify each opening reaction's retained equity
/// requirement before using these rows to value a funded reference.
pub(crate) fn build_reward_rows(
    representatives: &mut Representatives,
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    work: &mut dyn SolverWork,
) -> Result<JointRows> {
    if !law.wealth_independent()
        || representatives.nodes.iter().any(|node| node.state.wealth.is_some())
    {
        return Err("Unknown: reward build requires a wealth-independent physical law and exposure".into());
    }
    build_rows_inner(representatives, law, policy, economics, None, true, work)
}

fn build_rows_inner(
    representatives: &mut Representatives,
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    retain_rewards: bool,
    work: &mut dyn SolverWork,
) -> Result<JointRows> {
    if representatives.nodes.iter().all(|node| node.exposure == 0.0) {
        return Err("generator build needs conditional exposure points".into());
    }
    if counting.is_none() && representatives.nodes.iter().any(|node| node.exposure > 0.0 && node.state.core.fills != [0; 2]) {
        return Err("generator exposure carries cumulative fills without a counting extension".into());
    }
    if representatives.anchors != identity_anchors(counting) {
        return Err("generator rows are built with the anchors of their representation".into());
    }
    let seeds = representatives.nodes.len();
    reserve_solver_items::<usize>(work, seeds)?;
    reserve_solver_items::<std::result::Result<NodeRow, RowStatus>>(work, seeds)?;
    let mut order: Vec<_> = (0..seeds).collect();
    // Work on the largest declared exposure first. Preserve stable row
    // indices for incoming edges, Funding successors and publication.
    if counting.is_none() {
        order.sort_unstable_by(|&a, &b| {
            representatives.nodes[b].exposure.total_cmp(&representatives.nodes[a].exposure)
                .then_with(|| a.cmp(&b))
        });
    }
    let mut built = Vec::with_capacity(seeds);
    built.resize_with(seeds, || Err(RowStatus::Unbuilt));
    let coalesce_wealth = counting.is_none() && law.wealth_independent()
        && policy.reuse_wealth_domains() && representatives.wealth_cell_log_width.is_some();
    let mut expanded = Vec::new();
    if coalesce_wealth {
        reserve_solver_items::<bool>(work, seeds)?;
        expanded.try_reserve_exact(seeds).map_err(|_| {
            crate::control::inventory::allocation_refused(work, "solver resource exhausted: expanded row marks")
        })?;
        // Rows already present may back CSR generators from earlier policy
        // builds on this shared representation. Only rows appended during
        // this invocation are eligible for cell widening.
        expanded.resize(seeds, true);
    }
    let mut events = Vec::new();
    let mut predicted_at = None;
    let mut physical_marks = Vec::new();
    let mut scratch = crate::control::forecast::TiltScratch::default();
    let mut final_slot = false;
    if counting.is_none()
        && (retain_rewards || representatives.nodes.iter().any(|node| node.state.wealth.is_some()))
    {
        let refused = work.refusals();
        match Representatives::reserve_final_destination(work) {
            Ok(()) => final_slot = true,
            Err(_) if work.refused_since(refused) => work.recovered(),
            Err(error) => return Err(error),
        }
    }
    let group_successors = counting.is_none() && law.wealth_independent()
        && representatives.nodes.iter().any(|node| node.state.wealth.is_some());
    let mut batch_start = 0;
    let mut batch_end = seeds;
    let mut grow_order = true;
    let mut next = 0;
    while next < representatives.nodes.len() {
        if group_successors && next == batch_end {
            // Expansion order is local to this batch; incoming edges keep
            // their registration indices. Reuse the smaller workspace if
            // the pending layer cannot fit in a single batch.
            batch_start = next;
            order.clear();
            let pending = representatives.nodes.len() - next;
            if grow_order && pending > order.capacity() {
                let refused = work.refusals();
                let growth = reserve_solver_items::<usize>(work, pending - order.capacity())
                    .and_then(|()| order.try_reserve_exact(pending).map_err(|_| {
                        crate::control::inventory::allocation_refused(work, "solver resource exhausted: physical expansion order")
                    }));
                match growth {
                    Ok(()) => {}
                    Err(_) if work.refused_since(refused) => {
                        work.recovered();
                        grow_order = false;
                    }
                    Err(error) => return Err(error),
                }
            }
            batch_end = representatives.nodes.len().min(next.saturating_add(order.capacity()));
            order.extend(batch_start..batch_end);
            order.sort_unstable_by(|&a, &b| {
                PhysicalState::of(&representatives.nodes[a].state)
                    .cmp(&PhysicalState::of(&representatives.nodes[b].state))
                    .then_with(|| a.cmp(&b))
            });
            built.resize_with(batch_end, || Err(RowStatus::Unbuilt));
        }
        let index = order.get(next - batch_start).copied().unwrap_or(next);
        if coalesce_wealth && expanded.len() < representatives.len() {
            let additional = representatives.len() - expanded.len();
            let refused = work.refusals();
            let growth = reserve_solver_items::<bool>(work, additional)
                .and_then(|()| expanded.try_reserve_exact(additional).map_err(|_| {
                    crate::control::inventory::allocation_refused(work, "solver resource exhausted: expanded row marks")
                }));
            match growth {
                Ok(()) => expanded.resize(representatives.len(), false),
                Err(_) if work.refused_since(refused) => {
                    work.recovered();
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        if coalesce_wealth { expanded[index] = true; }
        let refused = work.refusals();
        let state = representatives.nodes[index].state;
        let row = match node_row(representatives, index, &state, law, policy, economics, counting, &expanded, work, &mut events, &mut predicted_at, &mut physical_marks, &mut scratch, &mut final_slot, retain_rewards) {
            // The economic-price proxy of one intermediate mark is not the
            // venue's settlement: a nonpositive proxy wealth does not
            // certify account ruin (ruin is certified only by the covered
            // terminal closeout, `terminal::covered_closeout`). Unknown.
            Ok(row) if row.ruin => Err(RowStatus::Missing(
                "Unknown: economic-price wealth reaches zero; the price proxy does not certify account ruin".into(),
            )),
            Ok(row) => Ok(row),
            Err(_) if work.refused_since(refused) => {
                work.recovered();
                break;
            }
            Err(error) if unknown(&error) => Err(RowStatus::Missing(error)),
            Err(error) => return Err(error),
        };
        let truncated = row.as_ref().is_ok_and(|row| row.truncated);
        if index < built.len() {
            built[index] = row;
        } else {
            built.push(row);
        }
        next += 1;
        if truncated {
            break;
        }
    }
    let nodes = representatives.nodes.len();
    built.resize_with(nodes, || Err(RowStatus::Unbuilt));
    // Absorbing stopped rows, by counted value.
    let codes: Vec<usize> = built.iter().flatten()
        .flat_map(|row| row.entries.keys().copied().filter(|&target| target >= STOPPED))
        .collect::<std::collections::BTreeSet<usize>>().into_iter().collect();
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
        frontier: None,
        frontier_complete: false,
        final_exit_certificate: None,
        stopped: stopped.clone(),
        tilt_response: counting.filter(|counting| counting.tilt_response).map(|_| [(); 2].map(|_| {
            let empty = || Coupling { row_start: vec![0], column: Vec::new(), value: Vec::new(), diagonal: Vec::new() };
            TiltCoupling { rate: empty(), increment: empty() }
        })),
    };
    let absorbing = (0..stopped.len()).map(|_| Ok(NodeRow::empty()));
    for row in built.into_iter().chain(absorbing) {
        let (row, status) = match row {
            Ok(row) if row.truncated => (row, RowStatus::Unbuilt),
            Ok(row) => (row, RowStatus::Built),
            Err(status) => (NodeRow::empty(), status),
        };
        if !row.frontier.is_empty() {
            rows.frontier = Some((rows.status.len(), row.frontier));
            rows.frontier_complete = row.frontier_complete;
        } else if row.truncated {
            rows.frontier_complete = false;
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
        if let Some(rewards) = &mut rows.reward_rows {
            rewards.push(crate::control::value::reward_moments::RewardRow {
                flow: row.cash_flow,
                marks: row.reward_marks.into_values().collect(),
            });
        }
        rows.reward.push(row.reward);
        rows.components.push(row.components);
        rows.status.push(status);
        rows.boundary_value.push(None);
    }
    if counting.is_none() {
        for (index, node) in representatives.nodes.iter().enumerate() {
            if matches!(rows.status[index], RowStatus::Unbuilt) && policy.wealth_is_final(&node.state.core) {
                if retain_rewards && rows.row_start[index] == rows.row_start[index + 1]
                    && rows.reward_rows.as_ref().is_some_and(|reward| reward[index].marks.is_empty())
                {
                    // There is no future monetary exposure under this same
                    // reference. Keep the incoming marked probability and
                    // cash on its source row; only the terminal row absorbs.
                    rows.status[index] = RowStatus::Built;
                } else if node.state.wealth.is_some() {
                    rows.boundary_value[index] = Some(Interval::point(0.0));
                }
            }
        }
    }
    rows.validate()?;
    Ok(rows)
}

impl JointRows {
    pub(crate) fn reward_rows(&self) -> Result<&[crate::control::value::reward_moments::RewardRow]> {
        if self.status.iter().any(|status| *status != RowStatus::Built) {
            return Err("Unknown: incomplete physical reward projection".into());
        }
        self.reward_rows.as_deref().ok_or_else(|| "generator has no marked monetary rows".into())
    }

    /// Certify the continuation on a funding-free disposal strip where the
    /// only exits of the truncated row end economic exposure. Until exit,
    /// the row earns its reward rate. At cutoff its remaining liability is
    /// the separately certified closeout. The absorbing projection replaces
    /// this continuation by its enclosure and keeps the frontier marks.
    pub(crate) fn certify_final_exit_frontier(
        &mut self, closeout: Interval, duration: Interval, policy: &dyn ReactivePolicy,
        representatives: &Representatives,
    ) -> Result<()> {
        closeout.validate()?;
        duration.validate()?;
        if duration.lower < 0.0 || !duration.upper.is_finite() {
            return Ok(());
        }
        let Some((row, marks)) = &self.frontier else { return Ok(()) };
        let row = *row;
        if self.price_increment.is_some() || self.tilt_response.is_some() || !self.frontier_complete
            || marks.iter().any(|mark| !policy.wealth_is_final(&mark.target.core))
            || self.column[self.row_start[row]..self.row_start[row + 1]].iter().any(|&target| {
                representatives.nodes.get(target).is_none_or(|node| !policy.wealth_is_final(&node.state.core))
            })
        {
            return Ok(());
        }
        let reward_rate = marks.iter().try_fold(self.reward[row], |rate, mark| {
            rate.add(mark.log_reward.scale(mark.rate)?)
        })?;
        reward_rate.validate()?;
        let edges = self.row_start[row]..self.row_start[row + 1];
        // Non-CSR marks all leave the source here: the source has a
        // closeout liability, while each omitted destination is final.
        let exit = self.rate[edges].iter().copied().chain(marks.iter().map(|mark| mark.rate))
            .try_fold(Interval::point(0.0), |sum, rate| sum.add(Interval::point(rate)))?;
        let elapsed = Interval::new(0.0, duration.upper)?;
        let log_survival = Interval::point(0.0).sub(elapsed.mul(exit)?)?;
        let survival = log_survival.exp()?.clamp(0.0, 1.0)?;
        // Integrate survival while the liability remains open. The
        // expected time in the source is at most both t and 1 / λ.
        let holding = if exit.lower > 0.0 {
            let reciprocal = Interval::point(1.0).div_positive(Interval::point(exit.lower))
                .map_or(duration.upper, |bound| bound.upper);
            Interval::new(0.0, duration.upper.min(reciprocal))?
        } else {
            elapsed
        };
        let value = survival.mul(closeout)?.add(holding.mul(reward_rate)?)?;
        self.final_exit_certificate = Some((row, value));
        Ok(())
    }

    /// Apply the absorbing boundary on the solver's copy of the CSR.
    pub(crate) fn project_final_exit_frontier(&mut self) {
        let Some((row, value)) = self.final_exit_certificate.take() else { return };
        let start = self.row_start[row];
        let end = self.row_start[row + 1];
        self.column.drain(start..end);
        self.rate.drain(start..end);
        for offset in &mut self.row_start[row + 1..] {
            *offset -= end - start;
        }
        self.diagonal[row] = 0.0;
        self.boundary_value[row] = Some(value);
        self.reward[row] = Interval::point(0.0);
        self.components[row] = ValueVector::zero();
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
        if let Some((_, marks)) = &self.frontier {
            bytes = bytes.saturating_add(vec_heap(marks));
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
            reward_rows: None,
            row_start, column, rate, diagonal, reward,
            components: vec![ValueVector::zero(); n],
            price_increment: None,
            status: vec![RowStatus::Built; n],
            boundary_value: vec![None; n],
            frontier: None,
            frontier_complete: false,
            final_exit_certificate: None,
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
        if let Some((row, marks)) = &self.frontier {
            if self.status.get(*row) != Some(&RowStatus::Unbuilt) || marks.is_empty() {
                return Err("invalid generator frontier row".into());
            }
            for mark in marks {
                if mark.target.wealth.is_none() || !(mark.rate.is_finite() && mark.rate > 0.0) {
                    return Err("invalid generator frontier mark".into());
                }
                mark.cash_change.validate()?;
                mark.log_reward.validate()?;
                mark.components.validate()?;
            }
        }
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
#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use joint_fill::tests::test_contract;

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
    /// leave the margin's Mark as it is, at either parity of the BBO sum and
    /// for bases on and between atoms of either sign.
    #[test]
    fn quantized_bases_keep_the_margin() {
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

    pub(crate) fn economics(contract: &crate::contracts::Contract) -> RowEconomics<'static> {
        // Leaked for the test's lifetime only.
        let contract: &'static crate::contracts::Contract = Box::leak(Box::new(contract.clone()));
        RowEconomics {
            pricing: EventPricing {
                contract, maker_fee: crate::control::reward::MakerFee::new(contract, 1_000_000).unwrap(), taker_fee: None,
            },
            tick_atoms: 1,
            segment_ns: 1_000_000,
        }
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
        let economics = economics(&contract);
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
            representatives.add_exposure(start, 1.0, &mut usize::MAX.clone()).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
            // Both sides filled once: the flat successor with no orders.
            let both = representatives.nodes.iter().position(|node| node.state.core.orders == [None; 2]).unwrap();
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
        let economics = economics(&contract);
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
            representatives.add_exposure(start, 1.0, &mut usize::MAX.clone()).unwrap();
        let rows = build_rows(&mut representatives, &law, &Refill, &economics, None, &mut usize::MAX.clone()).unwrap();
            let refilled = representatives.nodes.iter().any(|node| node.state.core.pending[0].is_some());
            assert_eq!(refilled, observed);
            assert_eq!(rows.components[0].resources[REQUESTS].upper, if observed { 2.0 } else { 0.0 });
            if observed {
                let pending = representatives.nodes.iter().position(|node| node.state.core.pending[0].is_some()).unwrap();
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
    /// not the .0137 of the mean A = 10: the two positions are two rows.
    #[test]
    fn a_mixed_queue_belief_is_not_read_at_its_mean() {
        let contract = test_contract();
        let economics = economics(&contract);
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
            representatives.add_exposure(state, 0.5, &mut usize::MAX.clone()).unwrap();
        }
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        // Each queue position is its own row; the belief is the equal
        // mixture over the two, read as such.
        assert_eq!(representatives.len(), 3);
        let filled = representatives.nodes.iter().position(|node| node.state.core.inventory == 1).unwrap();
        let rate = 0.5 * successor_mass(&rows, 0, filled) + 0.5 * successor_mass(&rows, 1, filled);
        let exact = 0.5 * poisson_at_least(5.0, 1) + 0.5 * poisson_at_least(5.0, 21);
        assert!((rate - exact).abs() < 1e-15, "{rate} {exact}");
        assert!((rate - 0.4966).abs() < 5e-5);
        assert!((poisson_at_least(5.0, 11) - 0.0137).abs() < 5e-5);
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
        let economics = economics(&contract);
        let mut start = base();
        start.core.orders[0] = Some(order(1, 100, 2));
        let law = Law(Box::new(|state: &ModelState| Ok(match state.core.orders[0] {
            Some(working) if working.remaining == 2 => {
                vec![PredictedEvent { rate: 3.0, marks: vec![mark(1.0, execution(0, 100, 1).to_vec(), true)] }]
            }
            _ => Vec::new(),
        })));
        let mut representatives = Representatives::default();
        representatives.add_exposure(start, 1.0, &mut usize::MAX.clone()).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        let after = representatives.nodes.iter().position(|node| node.state.core.inventory == 1).unwrap();
        let successor = representatives.nodes[after].state;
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
        let economics = economics(&contract);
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
        let economics = economics(&contract);
        let law = Law(Box::new(|_: &ModelState| Ok(vec![PredictedEvent {
            rate: 1.0, marks: vec![mark(0.9, vec![Change::EconomicBbo(Some([101, 102]))], true)],
        }])));
        let mut representatives = Representatives::default();
        representatives.add_exposure(base(), 1.0, &mut usize::MAX.clone()).unwrap();
        let error = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap_err();
        assert!(error.contains("normalized"), "{error}");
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
        let economics = economics(&contract);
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
        representatives.add_exposure(effected, 1.0, &mut usize::MAX.clone()).unwrap();
        let rows = build_rows(&mut representatives, &law, &EarlyCancel, &economics, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(rows.components[0].resources[REQUESTS].upper, 0.0);
        assert!(representatives.nodes.iter().all(|node| node.state.core.pending[0].is_some_and(|command| command.id == 9)));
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
        let (ordinary, until) = RowEconomics::ordinary(&contract, &model, 1, 2_000_000).unwrap();
        assert!(ordinary.pricing.taker_fee.is_none() && until.is_none() && ordinary.segment_ns == 2_000_000);
        let (disposal, _) = RowEconomics::disposal(&contract, &model, 1, 2_000_000).unwrap();
        assert!(disposal.pricing.taker_fee.is_some());
        assert_eq!(disposal.pricing.maker_fee, ordinary.pricing.maker_fee);
        contract.fee_schedule.as_mut().unwrap().expires_ms = Some(5);
        let (_, until) = RowEconomics::ordinary(&contract, &model, 1, 2_000_000).unwrap();
        assert_eq!(until, Some(5_000_000));
        assert!(RowEconomics::ordinary(&contract, &model, 1, 5_000_000).is_err());
    }

    /// The reduction's size, limit and unreported execution are state
    /// coordinates: long 15 with a sell of 10 whose Cancel is in flight and
    /// a Reduce of 5, against long 15 with a sell of 5 and a Reduce of 10,
    /// both after the old sell filled 5 (position 10), are different
    /// canonical states; a market and a touch-limit reduction are different
    /// classes; an executed reduction is another class.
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
        assert_ne!(small.canonical(), large.canonical());
        let mut representatives = Representatives::default();
        let rows = [small, large].map(|state| representatives.add_exposure(state, 1.0, &mut usize::MAX.clone()).unwrap());
        assert_ne!(rows[0], rows[1]);
        let market = reducing(5, 10, 0);
        assert_ne!(ClassKey::of(&market), ClassKey::of(&large));
        let mut executed = large;
        executed.core.reduce = executed.core.reduce.map(|reduce| joint_fill::InFlightReduce { executed: Some(7), ..reduce });
        assert_ne!(ClassKey::of(&executed), ClassKey::of(&large));
    }

    /// The observable ahead bound is a coordinate of the state, not of the
    /// class: two states differing only in its value share the class and
    /// are two canonical rows.
    #[test]
    fn the_ahead_bound_is_a_state_coordinate() {
        let mut low = base();
        let working = order(1, 100, 1);
        low.core.orders[0] = Some(working);
        low.core.ahead_bound[0] = Some((working.key, 2));
        let mut high = low;
        high.core.ahead_bound[0] = Some((working.key, 9));
        assert_eq!(ClassKey::of(&low), ClassKey::of(&high));
        let mut representatives = Representatives::default();
        representatives.add_exposure(low, 1.0, &mut usize::MAX.clone()).unwrap();
        representatives.add_exposure(high, 1.0, &mut usize::MAX.clone()).unwrap();
        assert_eq!(representatives.len(), 2);
        // Another generation's memory is no bound of this order, and a
        // working order without a bound is another class than one whose
        // bound is 0 (it is at the head as far as the Trader knows).
        let mut stale = low;
        stale.core.ahead_bound[0] = Some((OrderKey { id: 1, generation: 2 }, 0));
        let mut head = low;
        head.core.ahead_bound[0] = Some((working.key, 0));
        assert_ne!(ClassKey::of(&stale), ClassKey::of(&head));
        assert!(ClassKey::of(&head).duties[0].bounded && !ClassKey::of(&stale).duties[0].bounded);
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
