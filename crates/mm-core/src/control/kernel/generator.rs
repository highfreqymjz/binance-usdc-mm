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
    /// The other coordinates are its *left* limit, never a new live state.
    pub print_exit: bool,
    pub core: State,
    pub phase: [u8; 2],
    pub funding_cursor: usize,
}

/// Coordinates read by the frozen physical event law. Funding moves
/// between calendar segments and does not change the event prediction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct PhysicalState {
    print_exit: bool,
    core: State,
    phase: [u8; 2],
}

impl PhysicalState {
    fn of(state: &ModelState) -> Self {
        Self { print_exit: state.print_exit, core: state.core, phase: state.phase }
    }

    fn prediction_state(self) -> ModelState {
        ModelState { print_exit: self.print_exit, core: self.core, phase: self.phase, funding_cursor: 0 }
    }
}

impl ModelState {
    /// The canonical physical identity used by event prediction. Wealth and
    /// the Funding cursor live in the value coordinate and never affect this
    /// key.
    fn physical_state(self, anchors: &[OrderKey]) -> PhysicalState {
        PhysicalState {
            print_exit: self.print_exit,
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
        Self { print_exit: false, core, phase, funding_cursor: 0 }
    }

    /// Remove transient clocks and forecast counts, keeping the Funding cursor.
    pub(crate) fn without_transient(self) -> Self {
        let mut normalized = Self::normalized(self.core, self.phase, None);
        normalized.funding_cursor = self.funding_cursor;
        normalized.print_exit = self.print_exit;
        normalized
    }

    /// The exact identity of this state after generation renaming without
    /// counting anchors (`canonical_generations`): the form a canonical
    /// representation and a release table index it by.
    pub(crate) fn canonical(&self) -> Self {
        Self { print_exit: self.print_exit, core: canonical_generations(self.core, &identity_anchors(None)), phase: self.phase, funding_cursor: self.funding_cursor }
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

/// Immutable canonical events. Translate only the changes consumed by
/// the physical successor or the conditional fill response.
pub(crate) struct Prediction {
    // On a template hit, the contiguous trade and decay events consume
    // the current leaf's rates. The shared marks are never mutated.
    pub hawkes: Option<(usize, Arc<[f64]>)>,
    pub events: std::sync::Arc<Vec<PredictedEvent>>,
    pub shift: Option<super::joint_fill::PriceShift>,
}

/// The prediction interface (final design §1 `predict`): every event
/// channel at a representative state with its rate, joint mark law and
/// successor rule. An Err that starts with "Unknown" marks the row as
/// unavailable; it does not stop the other rows.
pub(crate) trait EventLaw {
    /// A successor outside the estimable depth domain. Only eligible
    /// for first exit when a separate, queue-independent cash envelope
    /// exists. Direct decision seeds always need their own event law.
    fn beyond_depth_support(&self, _state: &ModelState) -> bool { false }

    /// Before any exposure becomes executable the whole remaining cash
    /// can sometimes be enclosed without identifying a point trade law.
    fn censored_post(&self, _state: &ModelState, _work: &mut dyn SolverWork) -> Result<bool> { Ok(false) }

    fn sparse_frontier(&self, _state: &ModelState, _work: &mut dyn SolverWork) -> Result<bool> { Ok(false) }

    /// Known competing clocks and the first unresolved packet hazard.
    /// Only the stopped cash-moment graph can consume this projection.
    fn opening_race(&self, _state: &ModelState, _work: &mut dyn SolverWork) -> Result<Option<(Prediction, f64)>> { Ok(None) }

    fn predict(&self, state: &ModelState, contract: &crate::contracts::Contract, work: &mut dyn SolverWork) -> Result<Prediction>;
    fn disposal_depth(&self) -> Option<&super::super::model::DisposalDepthLaw> {
        None
    }
    /// The private fill price tilt this law's marks already carry
    /// (`forecast::tilt_fill_marks`): the point a tilt response is taken
    /// at. None: the marks carry none (θ⁰ = 0).
    fn fill_tilt(&self) -> Option<FillTilt> {
        None
    }
    /// The ETFSP boundary certificate of an unbuilt physical state over
    /// every remaining time in [0, `horizon`] seconds
    /// (`reward_moments::BoundaryCertificate`). None: the state has no
    /// certified continuation, and every row reaching it stays Unknown.
    /// The rolling reference guarantees a Maker continuation through T.
    fn boundary_certificate(
        &self, _state: &ModelState, _window: crate::control::publication::BoundaryWindow,
        _release: &crate::control::publication::ReleaseInputs<'_>,
        _work: &mut dyn SolverWork,
    ) -> Result<Option<crate::control::value::reward_moments::BoundaryCertificate>> {
        Ok(None)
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
        ModelState { print_exit: self.shape.print_exit, core, phase: self.shape.phase, funding_cursor: self.funding_cursor }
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

    #[cfg(test)]
    pub(crate) fn counting(counting: Counting) -> Self {
        Self { anchors: identity_anchors(Some(counting)), ..Self::default() }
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

/// Apply the wealth-independent part of the mark and the frozen reaction.
fn physical_successor(
    from: &ModelState,
    mark: &JointMark,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    shift: Option<super::joint_fill::PriceShift>,
) -> Result<PhysicalSuccessor> {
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
    if mark.observed && !next.liquidation(economics.pricing.contract)? {
        Observable::observe(&from.core, &mut next, economics.tick_atoms);
        let view = Observable::of(&ModelState::normalized(next, phase, None));
        for change in policy.react(&view)? {
            if !matches!(change, Change::Send { .. } | Change::Abandon { .. }) {
                return Err("reference policy may only send or abandon command intents".into());
            }
            if policy.finite_commitment() && !reuses_opening_reserve(&view, change, economics)? {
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
    let next = canonical_generations(next, &identity_anchors(counting));
    let state = PhysicalState::of(&ModelState::normalized_counts(next, phase, counts));
    Ok(PhysicalSuccessor { state, reward, maker, x_increment })
}

#[cfg(test)]
fn apply_mark(
    from: &ModelState,
    mark: &JointMark,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
) -> Result<Successor> {
    let physical = physical_successor(from, mark, policy, economics, counting, None)?;
    value_successor(from, physical)
}

fn value_successor(
    from: &ModelState,
    PhysicalSuccessor { state: physical, reward, maker, x_increment }: PhysicalSuccessor,
) -> Result<Successor> {
    let state = ModelState { print_exit: false, core: physical.core, phase: physical.phase, funding_cursor: from.funding_cursor };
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
    truncated: bool,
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
    /// The scratch trees last for one expansion only. A stencil is
    /// shared iff translation maps its entire marked support bijectively
    /// onto this actual row with identical R,D,S and cash evidence. The
    /// current flow, totals and resource vector remain anchor-specific.
    fn pack(&mut self, index: usize, states: &Representatives, built: &[BuiltRow]) {
        let here = &states.nodes[index];
        let template = (|| {
            if self.truncated || here.family == index || self.reward_marks.is_empty() { return None; }
            let base = built.get(here.family)?.as_ref().ok()?;
            let (marks, shift) = base.packed.as_ref()?;
            if base.truncated || *shift != 0 || marks.len() != self.reward_marks.len() { return None; }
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
        self.entries.clear();
        let marks = std::mem::take(&mut self.reward_marks);
        self.packed = Some(template.unwrap_or_else(|| (Arc::new(marks.into_values().collect()), 0)));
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
            truncated: false,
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
    work: &mut dyn SolverWork,
    prediction: &mut Option<(PhysicalState, Prediction)>,
    scratch: &mut crate::control::forecast::TiltScratch,
    final_slot: &mut bool,
    retain_rewards: bool,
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
        row.truncated = true;
        return Ok(row);
    }
    // The law reads the physical state alone (the Funding cursor moves
    // only at calendar boundaries): one prediction serves every cursor.
    let physical = PhysicalState::of(state);
    let race = if retain_rewards && counting.is_none() && law.censored_post(state, work)? {
        law.opening_race(state, work)?
    } else { None };
    let predicted = if let Some((known, rate)) = &race {
        if !rate.is_finite() || *rate <= 0.0 { return Err("Unknown: invalid censored packet rate".into()); }
        use crate::control::value::reward_moments::RewardEdge;
        work.reserve_memory(2 * std::mem::size_of::<(usize, RewardEdge)>() + 2 * std::mem::size_of::<(usize, (f64, f64))>())?;
        let target = representatives.register(&ModelState { print_exit: true, ..*state }, Some((work, true)))?;
        // The continuation includes the entire unknown jump (including
        // possible execution). Its cash must not also be charged here.
        let mut edge = RewardEdge::new(target);
        edge.absorb(*rate, Interval::point(0.0))?;
        row.reward_marks.insert(target, edge);
        row.entries.insert(target, (*rate, 0.0));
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
        if let Some(tilt) = law.fill_tilt()
            && tilt.tick_atoms != economics.tick_atoms
        {
            return Err(response_error("the law's fill price tilt is in another tick"));
        }
        scratch.admit(events.iter().map(|event| event.marks.len()).max().unwrap_or(0), work)?;
        row.tilt = Some(Box::default());
    }
    // Work and memory are admitted per mark below so a refusal preserves
    // the completed row prefix.
    // A unique mark can occupy both the ordered accumulator and final CSR.
    let entry_bytes = 2 * std::mem::size_of::<(usize, (f64, f64))>();
    let tilt_bytes = if respond { 5 * std::mem::size_of::<(usize, f64)>() } else { 0 };
    let stopped_bytes = if counting.is_some_and(|counting| counting.stop == StopRule::FirstPrintOrShift) {
        std::mem::size_of::<Option<Interval>>()
    } else {
        0
    };
    'event_pass: for (position, event) in events.iter().enumerate() {
        let rate = predicted.hawkes.as_ref().and_then(|(first, rates)|
            rates.get(position.checked_sub(*first)?)).copied().unwrap_or(event.rate);
        let refused = work.refusals();
        if let Err(error) = work.charge(event.marks.len().saturating_add(1)) {
            if !work.refused_since(refused) { return Err(error); }
            row.truncated = true;
            break 'event_pass;
        }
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
            let refused = work.refusals();
            if let Err(error) = work.charge(mark.changes.len().saturating_add(1)) {
                if !work.refused_since(refused) { return Err(error); }
                row.truncated = true;
                break 'event_pass;
            }
            let physical = physical_successor(state, mark, policy, economics, counting, predicted.shift)?;
            let mut successor = value_successor(state, physical)?;
            successor.reward.validate()?;
            let scored = successor.reward.profit;
            // The disposal's continuation renames the reached state; the
            // terminal test reads the state as the mark left it.
            let actual_target = successor.state;
            if counting.is_none() {
                successor.state = policy.continuation_state(successor.state);
            }
            let entry_bytes = entry_bytes + tilt_bytes + stopped_bytes;
            let refused = work.refusals();
            if let Err(error) = work.reserve_memory(entry_bytes) {
                if !work.refused_since(refused) { return Err(error); }
                work.recovered();
                row.truncated = true;
                break 'event_pass;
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
            let weight = Interval::point(rate).scale(mark.probability)?;
            if retain_rewards {
                use crate::control::value::reward_moments::RewardEdge;
                if !row.reward_marks.contains_key(&target) {
                    // One aggregate per successor, entry and node counted.
                    work.reserve_memory(std::mem::size_of::<(usize, RewardEdge)>().saturating_mul(2))?;
                }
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
                    let response = rate * slope[side];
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
    law: &dyn EventLaw,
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
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    horizon_ns: u64,
    disposal_horizon_ns: Option<u64>,
    support_ends: &[usize],
    local_floor: Option<usize>,
    boundary_width: BoundaryWidth<'_>,
    work: &mut dyn SolverWork,
) -> Result<JointRows> {
    let mut rows = RowAssembly::default();
    rows.local_floor = local_floor;
    rows.expand_reward(representatives, law, policy, economics, horizon_ns, disposal_horizon_ns,
        support_ends, boundary_width, work)?;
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
        use crate::control::value::reward_moments::RewardEdge;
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
            work.reserve_memory(2 * std::mem::size_of::<(usize, RewardEdge)>()
                + 2 * std::mem::size_of::<(usize, (f64, f64))>())?;
            let state = self.representatives.nodes[edge.target].state();
            let j = current.register(&state, Some((work, true)))?;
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
    TruncatedRow,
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
    pub(crate) local_floor: Option<usize>,
    pub(crate) priced_floor: usize,
    pub(crate) shared_horizon_ns: Option<u64>,
    pub(crate) widened: bool,
    pub(crate) resolution: Option<f64>,
}

impl RowAssembly {
    pub(crate) fn interrupted(&self) -> bool {
        self.interrupted
    }

    pub(crate) fn covers(&self, count: usize) -> bool {
        self.built.len() == count
    }

    pub(crate) fn expand_reward(
        &mut self, representatives: &mut Representatives, law: &dyn EventLaw,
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
        law: &dyn EventLaw,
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
        reserve_solver_items::<BuiltRow>(work, added_seeds)?;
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
        let mut priority = std::collections::BTreeSet::<(u8, u64, std::cmp::Reverse<usize>)>::new();
        // Per state: reach mass, own boundary width ΔV (negative: not yet
        // certified), and the estimated cost ĉ of building its row.
        let mut reach = Vec::<Frontier>::new();
        if retain_rewards {
            reserve_solver_items::<Frontier>(work, added_seeds)?;
            reach.extend(representatives.nodes[first..].iter().map(|node| Frontier { seed_successor: false, p: node.exposure, first: 0.0, second: 0.0, width: [0.0;3], cost: 1.0 }));
        }
        let mut local_floor = self.local_floor;
        let mut frontier_size = added_seeds.max(1);
        while first + next < representatives.nodes.len() {
            // Pay for one successor per first-layer slot before stopping.
            // With a delayed post the seed is a pending command, and its
            // accepted successor is the first row that can actually fill.
            if next == added_seeds && disposal_horizon.is_some() {
                frontier_size = (representatives.nodes.len() - first).max(1);
                local_floor = local_floor.map(|min| min.max(frontier_size));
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
            let restored = match &self.prior_rows {
                Some(cache) if retain_rewards && counting.is_none() =>
                    cache.restore(&state, index, representatives, work),
                _ => Ok(None),
            };
            let result = match restored {
                Ok(Some(row)) => { self.reused += 1; Ok(row) }
                Ok(None) => node_row(representatives, index, &state, law, policy, economics, counting, work, &mut prediction, &mut scratch, &mut final_slot, retain_rewards),
                Err(error) => Err(error),
            };
            let row = match result {
                Ok(row) => Ok(row),
                Err(_) if work.refused_since(refused) => {
                    self.stop = work.refusals().since(refused).map(ExpansionStop::from);
                    work.recovered();
                    break;
                }
                Err(error) if unknown(&error) => Err(RowStatus::Missing(error)),
                Err(error) => return Err(error),
            };
            let truncated = row.as_ref().is_ok_and(|row| row.truncated)
                && !state.core.liquidation(economics.pricing.contract)?;
            if sample && row.is_ok() && !truncated {
                priced_rows += 1;
            }
            if retain_rewards {
                let added = representatives.nodes.len() - first - reach.len();
                if added > 0 {
                    reserve_solver_items::<(Frontier, (u8, u64, usize), BuiltRow)>(work, added)?;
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
                            if matches!(old, Some(RowStatus::Unbuilt)) && width[0].is_finite() {
                                reach[target - first].p = -1.0;
                                continue;
                            }
                            reach[target - first].seed_successor = matches!(old, Some(RowStatus::Built))
                                || (next < added_seeds && local_floor.is_some() && disposal_horizon.is_some());
                            reach[target - first].width = width;
                            reach[target - first].cost = cost;
                        } else {
                            priority.remove(&reach[target - first].key(target));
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
                        priority.insert(reach[target - first].key(target));
                    }
                }
            }
            let row = row.map(|mut completed| {
                if retain_rewards {
                    completed.pack(index, representatives, built);
                }
                Box::new(completed)
            });
            if index < built.len() {
                built[index] = row;
            } else {
                built.push(row);
            }
            next += 1;
            if truncated {
                self.stop = Some(ExpansionStop::TruncatedRow);
                break;
            }
        }
        let nodes = representatives.nodes.len();
        if retain_rewards && nodes > built.len() {
            reserve_solver_items::<BuiltRow>(work, nodes - built.len())?;
        }
        built.resize_with(nodes, || Err(RowStatus::Unbuilt));
        self.fastest = fastest;
        self.edges = edges;
        self.final_slot = final_slot;
        // Liquidation is a real first exit. It must not stop other policies
        // from closing newly admitted states on this same representation.
        if retain_rewards {
            self.interrupted = built[first..].iter().zip(&representatives.nodes[first..]).any(|(row, node)| {
                let unfinished = match row {
                    Ok(row) => row.truncated,
                    Err(status) => matches!(status, RowStatus::Unbuilt),
                };
                unfinished && !policy.wealth_is_final(&node.state().core)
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
            reserve_solver_items::<BuiltRow>(work, nodes - built.len())?;
        }
        built.resize_with(nodes, || Err(RowStatus::Unbuilt));
        // Absorbing stopped rows, by counted value.
        let codes: Vec<usize> = if counting.is_some_and(|c| c.stop == StopRule::FirstPrintOrShift) {
            built.iter().flatten()
                .flat_map(|row| row.entries.range(STOPPED..).map(|(&target, _)| target))
                .collect::<std::collections::BTreeSet<_>>().into_iter().collect()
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
                Ok(row) if row.truncated => (*row, RowStatus::Unbuilt),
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
                rewards.push(crate::control::value::reward_moments::RewardRow {
                    price: representatives.nodes.get(rewards.len()).map(|node| {
                        let state = node.state();
                        (state.core.economic_bbo_atoms, state.core.inventory)
                    }),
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
                if matches!(rows.status[index], RowStatus::Unbuilt) && policy.wealth_is_final(&node.state().core) {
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
            RowStatus::Built => false,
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
        let n = self.len();
        if keep.windows(2).any(|pair| pair[0] >= pair[1]) || keep.last().is_some_and(|&last| last >= n)
            || self.price_increment.is_some() || self.tilt_response.is_some() || !self.stopped.is_empty()
        {
            return Err("invalid generator restriction".into());
        }
        let mut position = vec![None; n];
        for (k, &row) in keep.iter().enumerate() {
            position[row] = Some(k);
        }
        let entries: usize = keep.iter().map(|&row| self.row_start[row + 1] - self.row_start[row]).sum();
        work.charge(entries.saturating_add(keep.len()))?;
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
            out.status.push(self.status[row].clone());
            out.boundary_value.push(self.boundary_value[row]);
        }
        if let Some(rewards) = &self.reward_rows {
            reserve_solver_items::<crate::control::value::reward_moments::RewardRow>(work, keep.len())?;
            let mut restricted = Vec::with_capacity(keep.len());
            for &row in keep {
                let source = &rewards[row];
                let mut marks = Vec::with_capacity(source.marks.len());
                for mark in &source.marks {
                    let mut mark = mark.clone();
                    mark.target = position[mark.target].ok_or("generator restriction drops a marked successor")?;
                    marks.push(mark);
                }
                restricted.push(crate::control::value::reward_moments::RewardRow { price: source.price, flow: source.flow, marks });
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
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// ETFSP per-row certification: an unbuilt row certifies the rows
    /// reaching it only with a boundary certificate; a Missing row never
    /// does; rows not reaching either are certified regardless. A kept
    /// boundary row is an empty leaf of the restriction (its truncated
    /// entries stop at the projection's edge).
    #[test]
    fn certification_is_per_row_and_boundaries_are_leaves() {
        // 0 → 1 → 2 (unbuilt, truncated entry to 4); 3 → 4 (missing); 5 alone.
        let mut rows = JointRows::from_csr(
            vec![0, 1, 2, 3, 4, 4, 4], vec![1, 2, 4, 4], vec![1.0, 2.0, 0.5, 1.0],
            vec![Interval::point(0.0); 6],
        ).unwrap();
        rows.status[2] = RowStatus::Unbuilt;
        rows.status[4] = RowStatus::Missing("law".into());
        let mut work = usize::MAX;
        let none = rows.certified(&[false; 6], &mut work).unwrap();
        assert_eq!(none, vec![false, false, false, false, false, true]);
        let mut mask = [false; 6];
        mask[2] = true;
        // A mask on the Missing row is ignored: no finite continuation.
        mask[4] = true;
        let some = rows.certified(&mask, &mut work).unwrap();
        assert_eq!(some, vec![true, true, true, false, false, true]);
        let kept = rows.restrict(&[0, 1, 2], &mut work).unwrap();
        assert_eq!(kept.row_start, vec![0, 1, 2, 2]);
        assert_eq!(kept.diagonal[2], 0.0);
        assert_eq!(kept.status[2], RowStatus::Unbuilt);
    }

    /// The aggregated reward rows are part of the generator's heap.
    #[test]
    fn reward_aggregates_are_counted_in_heap_bytes() {
        use crate::control::value::reward_moments::{RewardEdge, RewardRow};
        let mut rows = JointRows::from_csr(vec![0, 1, 1], vec![1], vec![1.0], vec![Interval::point(0.0); 2]).unwrap();
        let before = rows.heap_bytes();
        let mut edge = RewardEdge::new(1);
        edge.absorb(1.0, Interval::point(2.0)).unwrap();
        let marks = vec![edge; 8];
        let edges = crate::control::inventory::vec_heap(&marks);
        rows.reward_rows = Some(vec![RewardRow { price: None, flow: Interval::point(0.0), marks }, RewardRow { price: None, flow: Interval::point(0.0), marks: Vec::new() }]);
        let table = crate::control::inventory::vec_heap(rows.reward_rows.as_ref().unwrap());
        assert_eq!(rows.heap_bytes(), before + table + edges);
    }
    use joint_fill::tests::test_contract;

    pub(crate) fn base() -> ModelState {
        let mark = crate::facts::OfficialMark::from_venue(100, 0, 0, 1).unwrap();
        let core = State {
            market: 0,
            economic_bbo_atoms: Some([100, 101]),
            touch_lots: [None; 2],
            own_level: [None; 2],
            official_mark_exact_atoms: Some(mark.exact_atoms().unwrap()),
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
        fn predict(&self, state: &ModelState, _contract: &crate::contracts::Contract, _: &mut dyn SolverWork) -> Result<Prediction> {
            Ok(Prediction { hawkes: None, events: std::sync::Arc::new((self.0)(state)?), shift: None })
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

    #[test]
    fn reused_marked_rows_equal_cold_rows_after_a_permutation() {
        let pricing = economics(&test_contract());
        let mut from = base();
        from.core.orders[0] = Some(order(1, 100, 1));
        let law = Law(Box::new(|state| Ok(if state.core.orders[0].is_some() {
            vec![PredictedEvent {
                rate: 2.0,
                marks: vec![mark(0.5, execution(0, 100, 1).to_vec(), true),
                    mark(0.5, vec![], false)],
            }]
        } else { Vec::new() })));
        let mut work = usize::MAX;
        let mut old = Representatives::default();
        old.add_exposure(from, 1.0, &mut work).unwrap();
        let rows = build_reward_rows(&mut old, &law, &Wait, &pricing, 1_000_000_000,
            None, &[], None, &mut |_, _| Ok([f64::INFINITY, 0., 0.]), &mut work).unwrap();
        let mut cache = PriorRows {
            carry: None,
            identity: String::new(), representatives: Arc::new(old), rows: Arc::new(rows),
        };
        let mut current = Representatives::default();
        let target = cache.representatives.nodes[1].state();
        current.admit(&target, &mut work).unwrap();
        let index = current.admit(&from, &mut work).unwrap();
        assert_ne!(index, 0);
        let warm = cache.restore(&from, index, &mut current, &mut work).unwrap().unwrap();
        let cold = node_row(&mut current, index, &from, &law, &Wait, &pricing, None, &mut work,
            &mut None, &mut Default::default(), &mut false, true).unwrap();
        assert_eq!((warm.cash_flow, warm.reward), (cold.cash_flow, cold.reward));
        assert_eq!(warm.reward_marks.len(), cold.reward_marks.len());
        assert!(warm.reward_marks[&0].maker.lower > 0.0);
        for (j, a) in warm.reward_marks {
            let b = cold.reward_marks[&j];
            assert_eq!((a.target, a.rate, a.first, a.second, a.maker, a.common_cash),
                (b.target, b.rate, b.first, b.second, b.maker, b.common_cash));
        }
        for status in [RowStatus::Unbuilt, RowStatus::Missing("no evidence".into())] {
            Arc::make_mut(&mut cache.rows).status[0] = status;
            assert!(cache.restore(&from, index, &mut current, &mut work).unwrap().is_none());
        }
    }

    /// Two committed one-lot orders, independent prints at 1/s, one
    /// second. No refill. Cancel leftovers at the cut and cross one tick
    /// from mid to flatten any inventory, paying the taker fee as well.
    #[test]
    fn finite_commitment_preserves_a_profitable_round_trip() {
        let growth = full_cut_growth(3, 1.0, 0);
        let p = 1.0 - (-1.0_f64).exp();
        // u(x) = log(1+x) for x ≥ 0, x − x²/2 for x < 0.
        let u = |x: f64| if x >= 0.0 { x.ln_1p() } else { x - x * x / 2.0 };
        let worst = p*p * u(1.79_f64 / 10_000.0) + 2.0*p*(1.0-p) * u(-0.22_f64 / 10_000.0);
        assert!(worst > 0.0 && growth.lower > 0.0 && growth.upper >= worst);
    }

    #[test]
    fn small_domain_full_cut_ranking() {
        // Full-cut uniformization at bae226995809bd611571121720a93e4278711147.
        // Mask bits are bid/ask. Instant cancel and touch liquidation at T.
        for (seconds, q, ranking, bounds) in [
            (1.0, 0, [3,0,1,2], [6.175071293793069e-5,0.0,-1.2642537602805275e-5,-1.3906918105258541e-5]),
            (0.125, 1, [3,2,1,0], [3.1196086012659564e-5,2.3383351407864277e-5,9.165871225084044e-6,0.0]),
            (0.125, -1, [3,1,2,0], [3.0403378214098522e-5,2.261826007569025e-5,8.165759596930942e-6,0.0]),
        ] {
            let keep = full_cut_growth(0, seconds, q);
            let mut scores = vec![(0, Interval::point(0.0))];
            for mask in 1..=3 {
                let value = full_cut_growth(mask, seconds, q);
                scores.push((mask, value.sub(keep).unwrap()));
            }
            scores.sort_by(|a,b| b.1.lower.total_cmp(&a.1.lower));
            for ((mask, score), (expected, bound)) in scores.into_iter().zip(ranking.into_iter().zip(bounds)) {
                assert_eq!(mask, expected);
                assert!((score.lower - bound).abs() <= score.upper - score.lower);
            }
        }
    }

    fn full_cut_growth(mask: u8, seconds: f64, inventory: i64) -> Interval {
        use crate::control::value::reward_moments::{RewardMoments, uniformize};
        let contract = joint_fill::tests::test_contract();
        let mut economics = economics(&contract);
        economics.pricing.taker_fee = Some(crate::control::reward::MakerFee::taker(&contract, 1_000_000).unwrap());
        let policy = crate::control::reference::ReferencePolicy { tick_atoms: 1, ..Default::default() };
        let mut point = base();
        point.core.economic_bbo_atoms = Some([100, 102]);
        point.core.inventory = inventory;
        point.core.orders = [(mask & 1 != 0).then(|| order(1, 100, 1)),
            (mask & 2 != 0).then(|| order(2, 102, 1))];
        let law = Law(Box::new(|state| Ok(state.core.orders.iter().enumerate()
            .filter_map(|(side, order)| order.map(|order| PredictedEvent {
                rate: 1.0, marks: vec![mark(1.0, execution(side, order.price_ticks, 1).to_vec(), true)],
            })).collect())));
        let mut work = usize::MAX;
        let mut states = Representatives::default();
        let start = states.add_exposure(point, 1.0, &mut work).unwrap();
        let rows = build_reward_rows(&mut states, &law, &policy, &economics, (seconds * 1e9) as u64, None, &[], None, &mut |_: &ModelState, _: &mut dyn SolverWork| Ok([f64::INFINITY, 0.0, 0.0]), &mut work).unwrap();
        let mut terminal = Vec::new();
        for node in &states.nodes {
            let q = node.state().core.inventory;
            let exit = if q == 0 { Interval::point(0.0) } else {
                economics.pricing.taker_reduction(price(&node.state().core).unwrap(),
                    usize::from(q > 0), q.unsigned_abs(), Interval::point(1.0)).unwrap().0
            };
            terminal.push(Some(RewardMoments::deterministic(exit).unwrap()));
        }
        let tolerance = RewardMoments { mean: Interval::point(1e-10), second: Interval::point(1e-10) };
        let (moments, _) = uniformize(&rows, &terminal, Interval::point(seconds), tolerance,
            Default::default(), &mut Default::default(), &mut work).unwrap();
        moments[start].unwrap().utility(Interval::point(10_000.0)).unwrap()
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
            let both = representatives.nodes.iter().position(|node| node.state().core.orders == [None; 2]).unwrap();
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
            let refilled = representatives.nodes.iter().any(|node| node.state().core.pending[0].is_some());
            assert_eq!(refilled, observed);
            assert_eq!(rows.components[0].resources[REQUESTS].upper, if observed { 2.0 } else { 0.0 });
            if observed {
                let pending = representatives.nodes.iter().position(|node| node.state().core.pending[0].is_some()).unwrap();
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
        let filled = representatives.nodes.iter().position(|node| node.state().core.inventory == 1).unwrap();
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
        // One own lot at 100, regardless of the two-lot original size.
        let mut work = 1_000_000usize;
        let marked = build_reward_rows(&mut representatives, &law, &Wait, &economics,
            1_000_000_000, None, &[], None, &mut |_, _| Ok([f64::INFINITY, 0.0, 0.0]), &mut work).unwrap();
        let graph = marked.reward_rows().unwrap();
        let zero = Interval::point(0.0);
        use crate::control::local::{Cash, Precision, price as price_segment};
        let end = vec![Cash::deterministic(zero).unwrap(); graph.len()];
        let out = price_segment(graph, [(0, 1.0, zero)], 1.0, &end,
            Precision { cash: 1e-9, square: 1e-9, notional: 1e-9 }, &mut work).unwrap();
        assert!(out.maker.contains(100.0 * (1.0 - (-3.0_f64).exp())));
        assert!(out.maker.upper - out.maker.lower < 1e-7);
        let after = representatives.nodes.iter().position(|node| node.state().core.inventory == 1).unwrap();
        let successor = representatives.nodes[after].state();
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
        assert!(representatives.nodes.iter().all(|node| node.state().core.pending[0].is_some_and(|command| command.id == 9)));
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
    fn an_amend_sent_after_a_hidden_fill_cannot_reopen_the_filled_lot() {
        let mut state = base();
        let key = OrderKey { id: 1, generation: 1 };
        state.core.orders[0] = Some(joint_fill::Order { key, price_ticks: 100, ahead: 0, remaining: 3 });
        state.core.apply_change([0; 2], Change::Serve { side: 0, price_ticks: 100, lots: 1 }).unwrap();
        let command = joint_fill::PendingCommand {
            id: 7, kind: joint_fill::CommandKind::Amend { previous_generation: 1 },
            key: OrderKey { generation: 2, ..key },
            replacement: Some(joint_fill::RequestedOrder { price_ticks: 99, lots: 3 }),
        };
        state.core.apply_change([0; 2], Change::Send { side: 0, command }).unwrap();
        assert_eq!(state.core.committed_lots().unwrap()[0], 2);
        assert_eq!(Observable::of(&state).in_flight[0].unwrap().replacement.unwrap().lots, 3);
        state.core.apply_change([0; 2], Change::Report { side: 0 }).unwrap();
        assert_eq!(Observable::of(&state).in_flight[0].unwrap().replacement.unwrap().lots, 2);
    }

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
