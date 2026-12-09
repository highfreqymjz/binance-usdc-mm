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
use super::{Result, SolverWork, reserve_solver_items};
use crate::control::interval::Interval;
use crate::control::reward::{CAPITAL_SECONDS, EconomicPrice, OperatingConstraints, REQUESTS, ValueVector};
use crate::joint::control::OrderKey;
use std::collections::BTreeMap;

/// The model state of a representative: the private and public
/// coordinates of `joint_fill::State` with absolute time, cumulative fills
/// and accrued cash removed (they are not state axes), and the phase of
/// each side's command clock (finite phase approximation of its answer
/// law, supplied by the event law).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct ModelState {
    pub core: State,
    pub phase: [u8; 2],
}

impl ModelState {
    /// Strip the coordinates that are not state axes. With a counting
    /// extension the counted fills of the target generation stay.
    pub(crate) fn normalized(mut core: State, phase: [u8; 2], counted: Option<(usize, u64)>) -> Self {
        core.time = 0;
        core.fills = [0; 2];
        if let Some((side, count)) = counted {
            core.fills[side] = count;
        }
        core.trading_cash_change = joint_fill::TradingCashChange::default();
        core.sent_ns = [None; 2];
        core.booked_funding = None;
        Self { core, phase }
    }
}

/// What the Trader can observe of a model state: the reference policy
/// reads only this. A side whose command effect has happened but whose
/// receipt has not arrived shows its order as unknown, with the command
/// still in flight; fitted command phases are latent and not shown, so
/// observation-equivalent latent states share one decision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observable {
    pub condition: usize,
    pub inventory: i64,
    pub economic_bbo_atoms: Option<[i64; 2]>,
    /// The public external lots at each best level.
    pub touch_lots: [Option<u64>; 2],
    pub official_mark_exact_atoms: Option<i128>,
    pub orders: [Option<joint_fill::Order>; 2],
    pub in_flight: [Option<joint_fill::PendingCommand>; 2],
    pub waiting: [Option<joint_fill::DeferredCommand>; 2],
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
            if core.awaiting_receipt[side].is_some() {
                orders[side] = None;
            }
            // The true queue ahead is latent (§3 FIFO, §4.1): the Trader
            // holds only a belief of it, so the policy never reads it.
            if let Some(order) = &mut orders[side] {
                order.ahead = 0;
            }
        }
        Self {
            condition: core.market,
            inventory,
            economic_bbo_atoms: core.economic_bbo_atoms,
            touch_lots: core.touch_lots,
            official_mark_exact_atoms: core.official_mark_exact_atoms,
            orders,
            in_flight: core.pending,
            waiting: core.deferred,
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
}

/// The frozen reference policy: after an observed event, the command
/// intents it sends from the observable belief alone.
pub(crate) trait ReactivePolicy {
    fn react(&self, observed: &Observable) -> Result<Vec<Change>>;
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
}

/// A class of states that never mix: the order/command structure of both
/// sides, the public condition leaf, the signed inventory and the counted
/// fills of a counting extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClassKey {
    pub duties: [SideDuty; 2],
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
        };
        Self {
            duties: [duty(0), duty(1)],
            condition: core.market,
            inventory: core.inventory,
            counted: core.fills,
        }
    }
}

/// Numeric features a leaf splits on: X in ticks, the Mark basis M − X in
/// ticks, the command phases, and per side the order's distance behind
/// the own-side touch, its remaining lots and the lots ahead, then the
/// external lots displayed at each best level.
pub(crate) const FEATURES: usize = 13;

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
    let basis = match (core.official_mark_exact_atoms, core.economic_bbo_atoms) {
        (Some(mark), Some(_)) => mark as f64 / 10f64.powi(i32::from(crate::facts::MARK_EXACT_SCALE)) / tick - x,
        _ => 0.0,
    };
    let mut out = [0.0; FEATURES];
    out[0] = x;
    out[1] = basis;
    out[2] = f64::from(state.phase[0]);
    out[3] = f64::from(state.phase[1]);
    for side in 0..2 {
        if let Some(order) = core.orders[side] {
            let behind = if side == 0 { touch[0] - order.price_ticks as f64 } else { order.price_ticks as f64 - touch[1] };
            out[4 + 3 * side] = behind;
            out[5 + 3 * side] = order.remaining as f64;
            out[6 + 3 * side] = order.ahead as f64;
        }
    }
    // The external lots at each best level (−1 where untracked).
    for side in 0..2 {
        out[11 + side] = core.touch_lots[side].map_or(-1.0, |lots| lots as f64);
    }
    if out.iter().any(|value| !value.is_finite()) {
        return Err("generator feature overflow".into());
    }
    Ok(out)
}

/// A leaf of a class's numeric split tree: its support box, half-open
/// [lower, upper) on every feature, and its conditional integration points
/// (§4.2). A leaf with exposure points (ω_z > 0 from the caller's real
/// conditional exposure or structural model) is defined by them alone. A
/// leaf reached only through successors uses its declared target
/// distribution: the arrival flux into each reached point, by parent leaf,
/// ω_z' = Σ_parents Σ_{z∈parent} (ω_z/W_parent) κ(z → z').
#[derive(Clone, Debug)]
pub(crate) struct Leaf {
    pub class: ClassKey,
    pub lower: [f64; FEATURES],
    pub upper: [f64; FEATURES],
    pub exposure: Vec<(ModelState, f64)>,
    pub arrivals: BTreeMap<ModelState, BTreeMap<usize, f64>>,
}

impl Leaf {
    fn contains(&self, point: &[f64; FEATURES]) -> bool {
        (0..FEATURES).all(|axis| self.lower[axis] <= point[axis] && point[axis] < self.upper[axis])
    }

    /// The integration points of the row and their weights ω_z.
    pub(crate) fn points(&self) -> Vec<(ModelState, f64)> {
        if !self.exposure.is_empty() {
            return self.exposure.clone();
        }
        self.arrivals.iter()
            .map(|(state, flux)| (*state, flux.values().sum::<f64>()))
            .filter(|(_, weight)| *weight > 0.0)
            .collect()
    }

    fn whole(class: ClassKey) -> Self {
        Self {
            class,
            lower: [f64::NEG_INFINITY; FEATURES],
            upper: [f64::INFINITY; FEATURES],
            exposure: Vec::new(),
            arrivals: BTreeMap::new(),
        }
    }
}

/// The leaf set: leaves grouped by class. The leaves of one class
/// partition its feature space, so the hard projection is unique.
#[derive(Clone, Debug, Default)]
pub(crate) struct Representatives {
    pub leaves: Vec<Leaf>,
    by_class: BTreeMap<ClassKey, Vec<usize>>,
}

pub(crate) enum Projection {
    Leaf(usize),
    /// A class with no leaf yet: closure adds its coarse leaf.
    NewClass,
}

impl Representatives {
    pub(crate) fn project(&self, state: &ModelState, tick_atoms: i64) -> Result<Projection> {
        let Some(leaves) = self.by_class.get(&ClassKey::of(state)) else {
            return Ok(Projection::NewClass);
        };
        let point = features(state, tick_atoms)?;
        let mut found = leaves.iter().copied().filter(|&leaf| self.leaves[leaf].contains(&point));
        let leaf = found.next().ok_or("generator class leaves do not cover a successor")?;
        if found.next().is_some() {
            return Err("generator class leaves overlap".into());
        }
        Ok(Projection::Leaf(leaf))
    }

    /// The coarse leaf of a new class, covering its whole feature space.
    fn add_class(&mut self, state: &ModelState) -> Result<usize> {
        let class = ClassKey::of(state);
        if self.by_class.contains_key(&class) {
            return Err("generator class already has leaves".into());
        }
        let index = self.leaves.len();
        self.leaves.push(Leaf::whole(class));
        self.by_class.insert(class, vec![index]);
        Ok(index)
    }

    /// Add one conditional exposure point with weight ω_z > 0 (stay time
    /// or a declared target condition distribution) to the leaf holding
    /// it, opening its class's coarse leaf if needed. The same point twice
    /// adds its weights.
    pub(crate) fn add_exposure(&mut self, state: ModelState, weight: f64, tick_atoms: i64) -> Result<usize> {
        if !(weight.is_finite() && weight > 0.0) {
            return Err("generator exposure weight must be positive and finite".into());
        }
        if state != ModelState::normalized(state.core, state.phase, Some((0, state.core.fills[0])))
            && state != ModelState::normalized(state.core, state.phase, Some((1, state.core.fills[1])))
        {
            return Err("generator exposure point carries coordinates that are not state axes".into());
        }
        let leaf = match self.project(&state, tick_atoms)? {
            Projection::Leaf(leaf) => leaf,
            Projection::NewClass => self.add_class(&state)?,
        };
        let points = &mut self.leaves[leaf].exposure;
        match points.iter_mut().find(|(point, _)| *point == state) {
            Some((_, existing)) => *existing += weight,
            None => points.push((state, weight)),
        }
        Ok(leaf)
    }

    /// Split one leaf at `threshold` on `axis`: the leaf keeps the lower
    /// part, a new leaf takes the upper part. Its integration points move
    /// with their features; both parts must keep at least one point.
    pub(crate) fn split(&mut self, leaf: usize, axis: usize, threshold: f64, tick_atoms: i64) -> Result<usize> {
        let parent = self.leaves.get(leaf).ok_or("unknown generator leaf")?.clone();
        if axis >= FEATURES || !threshold.is_finite()
            || !(parent.lower[axis] < threshold && threshold < parent.upper[axis])
        {
            return Err("invalid generator leaf split".into());
        }
        let mut lower = Leaf { exposure: Vec::new(), arrivals: BTreeMap::new(), ..parent.clone() };
        lower.upper[axis] = threshold;
        let mut upper = Leaf { exposure: Vec::new(), arrivals: BTreeMap::new(), ..parent.clone() };
        upper.lower[axis] = threshold;
        for (state, weight) in parent.exposure {
            let part = if features(&state, tick_atoms)?[axis] < threshold { &mut lower } else { &mut upper };
            part.exposure.push((state, weight));
        }
        for (state, flux) in parent.arrivals {
            let part = if features(&state, tick_atoms)?[axis] < threshold { &mut lower } else { &mut upper };
            part.arrivals.insert(state, flux);
        }
        let empty = |part: &Leaf| part.exposure.is_empty() && part.arrivals.is_empty();
        if empty(&lower) || empty(&upper) {
            return Err("generator split leaves a part without integration points".into());
        }
        let index = self.leaves.len();
        self.leaves[leaf] = lower;
        self.leaves.push(upper);
        self.by_class.get_mut(&parent.class).ok_or("generator class lost its leaves")?.push(index);
        Ok(index)
    }
}

/// Counting extension for T/C: fills of one generation on one side,
/// capped at the largest k a consumer reads. Fills of any later
/// generation are not counted (the target's count freezes when it ends).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Counting {
    pub side: usize,
    pub generation: OrderKey,
    pub cap: u64,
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

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum RowStatus {
    Built,
    /// The event law or a successor could not be read; the row is absent
    /// and every value depending on it is unavailable.
    Missing(String),
    /// The work budget stopped before this row was built.
    Unbuilt,
}

/// The sparse generator, rewards and (on request) X tilt of one build.
/// Off-diagonal entries are CSR by row; the diagonal is separate.
#[derive(Clone, Debug)]
pub(crate) struct JointRows {
    pub row_start: Vec<usize>,
    pub column: Vec<usize>,
    pub rate: Vec<f64>,
    pub diagonal: Vec<f64>,
    /// Scored reward rate b_i (USDC per second), with its enclosure.
    pub reward: Vec<Interval>,
    /// Unscored components of b_i: profit, running risk, resources.
    pub components: Vec<ValueVector>,
    /// L¹: rate-weighted X increments in ticks, CSR off-diagonal plus the
    /// diagonal of real self-loops. Built with a counting extension.
    pub tilt: Option<Tilt>,
    pub status: Vec<RowStatus>,
}

#[derive(Clone, Debug)]
pub(crate) struct Tilt {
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
    let mut counted = counting.map(|counting| from.core.fills[counting.side]);
    let x_before = x_ticks(&from.core, economics.tick_atoms);
    let apply = |next: &mut State, change: Change, reward: &mut ValueVector, counted: &mut Option<u64>| -> Result<()> {
        match change {
            Change::EconomicBbo(bbo) => {
                let before = price(next)?;
                next.economic_bbo_atoms = bbo;
                economics.pricing.price_move(reward, next.inventory, before, price(next)?)?;
            }
            Change::OfficialMark { exact_atoms } => {
                crate::control::reward::AccountingMark::from_exact_atoms(exact_atoms)?;
                next.official_mark_exact_atoms = Some(exact_atoms);
            }
            Change::FundingRateSupport { .. } => {
                return Err("Funding settlements are calendar jumps of the value equation, not event marks".into());
            }
            Change::Reduction { side, filled_lots, cost_ticks, .. } => {
                // Priced against X before the position moves.
                let x = price(next)?;
                next.apply_change([0; 2], change)?;
                let (profit, _) = economics.pricing.taker_reduction(x, side, filled_lots, cost_ticks)?;
                reward.profit = reward.profit.add(profit)?;
            }
            change => {
                if matches!(change, Change::Send { .. }) {
                    reward.resources[REQUESTS] = reward.resources[REQUESTS].add(Interval::point(1.0))?;
                }
                if let Some(fill) = next.apply_change([0; 2], change)? {
                    let (profit, _) = economics.pricing.maker_execution(price(next)?, fill)?;
                    reward.profit = reward.profit.add(profit)?;
                    if let (Some(counting), Some(count)) = (counting, counted.as_mut())
                        && fill.side == counting.side && fill.key == counting.generation
                    {
                        *count = count.saturating_add(fill.lots).min(counting.cap);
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
    if mark.observed {
        let view = Observable::of(&ModelState::normalized(next, phase, None));
        for change in policy.react(&view)? {
            if !matches!(change, Change::Send { .. } | Change::Abandon { .. }) {
                return Err("reference policy may only send or abandon command intents".into());
            }
            apply(&mut next, change, &mut reward, &mut counted)?;
        }
    }
    let x_after = x_ticks(&next, economics.tick_atoms);
    let x_increment = match (x_before, x_after) {
        (Some(before), Some(after)) => after - before,
        (None, None) => 0.0,
        _ => return Err("Unknown: a mark changes whether X is identified".into()),
    };
    let counted = counting.zip(counted).map(|(counting, count)| (counting.side, count));
    Ok(Successor { state: ModelState::normalized(next, phase, counted), reward, x_increment })
}

/// The successor of one mark under a reaction policy and its reward, as
/// the rows apply it (no counting extension): what a policy improvement
/// scores per candidate reaction.
pub(crate) fn mark_successor(
    from: &ModelState, mark: &JointMark, policy: &dyn ReactivePolicy, economics: &RowEconomics<'_>,
) -> Result<(ModelState, ValueVector)> {
    let successor = apply_mark(from, mark, policy, economics, None)?;
    Ok((successor.state, successor.reward))
}

fn unknown(error: &str) -> bool {
    error.starts_with("Unknown")
}

/// One leaf's aggregated row before CSR assembly.
struct LeafRow {
    entries: BTreeMap<usize, (f64, f64)>,
    self_increment: f64,
    components: ValueVector,
    reward: Interval,
    /// Flux ω_z/W κ into each reached successor point, by target leaf.
    outflow: BTreeMap<usize, BTreeMap<ModelState, f64>>,
}

impl LeafRow {
    fn empty() -> Self {
        Self {
            entries: BTreeMap::new(),
            self_increment: 0.0,
            components: ValueVector::zero(),
            reward: Interval::point(0.0),
            outflow: BTreeMap::new(),
        }
    }
}

/// L̄_ij, b̄_i of one leaf: every integration point z with weight ω_z/W,
/// every predicted event and joint mark at z, applied in real order with
/// the reaction on observed events, projected to its leaf.
fn leaf_row(
    representatives: &mut Representatives,
    index: usize,
    points: &[(ModelState, f64)],
    law: &dyn EventLaw,
    policy: &dyn ReactivePolicy,
    economics: &RowEconomics<'_>,
    counting: Option<Counting>,
    work: &mut dyn SolverWork,
) -> Result<LeafRow> {
    let total: f64 = points.iter().map(|(_, weight)| weight).sum();
    if !(total.is_finite() && total > 0.0) {
        return Err("Unknown: no conditional exposure reaches this leaf".into());
    }
    let mut row = LeafRow::empty();
    let mut events = Vec::new();
    for (state, weight) in points {
        let share = weight / total;
        events.clear();
        law.predict(state, &mut events, work)?;
        // Running capital time of the point's actual orders.
        if let Some(mark) = margin_mark_atoms(&state.core)? {
            let hold = economics.pricing.hold(&state.core, mark, Interval::point(1.0), economics.segment_ns)?;
            row.components.resources[CAPITAL_SECONDS] = row.components.resources[CAPITAL_SECONDS]
                .add(hold.resources[CAPITAL_SECONDS].scale(share)?)?;
            row.reward = row.reward.add(economics.constraints.score(&hold)?.scale(share)?)?;
        } else if state.core.inventory != 0 || !state.core.settled() {
            return Err("Unknown: a state with exposure has no Official Mark for its capital".into());
        }
        for event in &events {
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
            for mark in &event.marks {
                let flux = share * event.rate * mark.probability;
                if flux == 0.0 {
                    continue;
                }
                let successor = apply_mark(state, mark, policy, economics, counting)?;
                let scored = economics.constraints.score(&successor.reward)?;
                row.reward = row.reward.add(scored.scale(flux)?)?;
                row.components = row.components.add(&successor.reward.scale(Interval::point(flux))?)?;
                let target = match representatives.project(&successor.state, economics.tick_atoms)? {
                    Projection::Leaf(target) => target,
                    Projection::NewClass => {
                        reserve_solver_items::<Leaf>(work, 1)?;
                        representatives.add_class(&successor.state)?
                    }
                };
                if target == index {
                    row.self_increment += flux * successor.x_increment;
                } else {
                    let entry = row.entries.entry(target).or_insert((0.0, 0.0));
                    entry.0 += flux;
                    entry.1 += flux * successor.x_increment;
                }
                if representatives.leaves[target].exposure.is_empty() {
                    *row.outflow.entry(target).or_default().entry(successor.state).or_insert(0.0) += flux;
                }
            }
        }
    }
    Ok(row)
}

/// Replace the arrivals one parent sends into one reached leaf; true when
/// they changed beyond rounding.
fn replace_arrivals(leaf: &mut Leaf, parent: usize, flux: &BTreeMap<ModelState, f64>) -> bool {
    let old: BTreeMap<ModelState, f64> = leaf.arrivals.iter()
        .filter_map(|(state, by_parent)| by_parent.get(&parent).map(|value| (*state, *value)))
        .collect();
    let same = old.len() == flux.len() && old.iter().zip(flux).all(|((a, x), (b, y))| {
        a == b && (x - y).abs() <= 16.0 * f64::EPSILON * x.abs().max(y.abs())
    });
    if same {
        return false;
    }
    for by_parent in leaf.arrivals.values_mut() {
        by_parent.remove(&parent);
    }
    leaf.arrivals.retain(|_, by_parent| !by_parent.is_empty());
    for (state, value) in flux {
        leaf.arrivals.entry(*state).or_default().insert(parent, *value);
    }
    true
}

/// Build the condition-flow rows (§4.2) of every leaf: the caller's
/// exposure leaves, and each leaf reached from them, until the reached
/// points and their arrival weights are stationary or the work stops.
/// Rows are rebuilt whenever a reached leaf's integration points change.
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
    for leaf in &mut representatives.leaves {
        if counting.is_none() && leaf.exposure.iter().any(|(state, _)| state.core.fills != [0; 2]) {
            return Err("generator exposure carries cumulative fills without a counting extension".into());
        }
        leaf.arrivals.clear();
    }
    let mut built: Vec<Option<std::result::Result<LeafRow, RowStatus>>> = Vec::new();
    let mut dirty: std::collections::BTreeSet<usize> = (0..representatives.leaves.len()).collect();
    let mut exhausted = false;
    while let Some(index) = dirty.pop_first() {
        built.resize_with(representatives.leaves.len(), || None);
        let points = representatives.leaves[index].points();
        if points.is_empty() {
            // Reached by nothing yet: built when arrivals come.
            built[index] = None;
            continue;
        }
        let row = match leaf_row(representatives, index, &points, law, policy, economics, counting, work) {
            Ok(row) => Ok(row),
            Err(error) if crate::control::inventory::solver_resource_exhausted(&error) => {
                exhausted = true;
                dirty.insert(index);
                break;
            }
            Err(error) if unknown(&error) => Err(RowStatus::Missing(error)),
            Err(error) => return Err(error),
        };
        let (no_outflow, no_flux) = (BTreeMap::new(), BTreeMap::new());
        let outflow = row.as_ref().map_or(&no_outflow, |row| &row.outflow);
        for target in 0..representatives.leaves.len() {
            if !representatives.leaves[target].exposure.is_empty() {
                continue;
            }
            let flux = outflow.get(&target).unwrap_or(&no_flux);
            if replace_arrivals(&mut representatives.leaves[target], index, flux) {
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
    let mut rows = JointRows {
        row_start: vec![0],
        column: Vec::new(),
        rate: Vec::new(),
        diagonal: Vec::new(),
        reward: Vec::new(),
        components: Vec::new(),
        tilt: counting.map(|_| Tilt { row_start: vec![0], column: Vec::new(), value: Vec::new(), diagonal: Vec::new() }),
        status: Vec::new(),
    };
    for row in built {
        let row = row.unwrap_or_else(|| Err(RowStatus::Missing("Unknown: no conditional exposure reaches this leaf".into())));
        let (row, status) = match row {
            Ok(row) => (row, RowStatus::Built),
            Err(status) => (LeafRow::empty(), status),
        };
        reserve_solver_items::<(usize, f64)>(work, row.entries.len())?;
        let mut departure = 0.0;
        for (&target, &(rate, increment)) in &row.entries {
            if !(rate.is_finite() && rate >= 0.0 && increment.is_finite()) {
                return Err("generator row entry is not finite".into());
            }
            rows.column.push(target);
            rows.rate.push(rate);
            departure += rate;
            if let Some(tilt) = &mut rows.tilt {
                tilt.column.push(target);
                tilt.value.push(increment);
            }
        }
        rows.row_start.push(rows.column.len());
        rows.diagonal.push(-departure);
        if let Some(tilt) = &mut rows.tilt {
            tilt.row_start.push(tilt.column.len());
            tilt.diagonal.push(row.self_increment);
        }
        rows.reward.push(row.reward);
        rows.components.push(row.components);
        rows.status.push(status);
    }
    rows.validate()?;
    Ok(rows)
}

impl JointRows {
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
        if let Some(tilt) = &self.tilt
            && (tilt.row_start != self.row_start || tilt.column != self.column
                || tilt.value.len() != self.rate.len() || tilt.diagonal.len() != n)
        {
            return Err("generator tilt does not share the generator pattern".into());
        }
        Ok(())
    }
}

/// T/C functionals at horizon s: g(s) = e^{sL} g₀ and
/// w(s) = ∫₀ˢ e^{(s−v)L} L¹ e^{vL} g₀ dv, the derivative of e^{s(L+θL¹)} g₀
/// at θ = 0, with their uniformization errors in the ∞ norm.
#[derive(Clone, Debug)]
pub(crate) struct TiltedMoments {
    pub probability: Vec<f64>,
    pub price: Vec<f64>,
    pub probability_error: f64,
    pub price_error: f64,
}

/// ln P(N ≥ r) bound for N ~ Poisson(λ), r > λ (Chernoff).
fn upper_tail(lambda: f64, r: u64) -> f64 {
    let r = r as f64;
    if r <= lambda {
        return 0.0;
    }
    -lambda + r * (1.0 + lambda.ln() - r.ln())
}

/// ln P(N ≤ l) bound for N ~ Poisson(λ), l < λ (Chernoff).
fn lower_tail(lambda: f64, l: u64) -> f64 {
    let l = l as f64;
    if l >= lambda {
        return 0.0;
    }
    if l == 0.0 {
        return -lambda;
    }
    -lambda + l * (1.0 + lambda.ln() - l.ln())
}

/// Uniformization of the block system g' = Lg, w' = Lw + L¹g, w(0) = 0:
/// with Λ ≥ max departure and P = I + L/Λ (stochastic),
/// (g_{n+1}, w_{n+1}) = (P g_n, P w_n + (L¹/Λ) g_n) and the Poisson(Λs)
/// mixture of the iterates with Fox–Glynn window weights (ratio recurrence
/// from the mode, normalized over the window). The window has Chernoff
/// tail bounds;
/// ‖g_n‖ ≤ ‖g₀‖ and ‖w_n‖ ≤ n ‖L¹‖ ‖g₀‖ / Λ give the truncation errors
/// (the price error uses the first-moment tail Σ_{n≥R} n π_n = λ P(N ≥ R−1)).
pub(crate) fn uniformized_moments(
    rows: &JointRows,
    initial: &[f64],
    seconds: f64,
    tolerance: f64,
    work: &mut dyn SolverWork,
) -> Result<TiltedMoments> {
    rows.validate()?;
    let n = rows.len();
    let tilt = rows.tilt.as_ref().ok_or("T/C needs the X tilt of a counting extension")?;
    if initial.len() != n || initial.iter().any(|value| !value.is_finite())
        || !(seconds.is_finite() && seconds >= 0.0) || !(tolerance > 0.0 && tolerance < 1.0)
    {
        return Err("invalid T/C uniformization input".into());
    }
    if let Some(row) = rows.status.iter().position(|status| *status != RowStatus::Built) {
        return Err(format!("Unknown: T/C reads generator row {row}, which is not built"));
    }
    let departure = rows.diagonal.iter().map(|value| -value).fold(0.0, f64::max);
    let uniform = if departure > 0.0 { departure } else { 1.0 };
    let tilt_norm = (0..n).map(|i| {
        tilt.diagonal[i].abs() + tilt.value[tilt.row_start[i]..tilt.row_start[i + 1]].iter().map(|v| v.abs()).sum::<f64>()
    }).fold(0.0, f64::max);
    let initial_norm = initial.iter().fold(0.0_f64, |most, value| most.max(value.abs()));
    let lambda = uniform * seconds;
    let ln_tolerance = tolerance.ln();
    let mut right = lambda.ceil() as u64 + 1;
    while upper_tail(lambda, right - 1).max(upper_tail(lambda, right)) > ln_tolerance {
        right = right.checked_add(1).ok_or("uniformization window overflow")?;
    }
    let mut left = lambda.floor() as u64;
    while left > 0 && lower_tail(lambda, left.saturating_sub(1)) > ln_tolerance {
        left -= 1;
    }
    let left_mass = if left == 0 { 0.0 } else { lower_tail(lambda, left - 1).exp() };
    let right_mass = upper_tail(lambda, right).exp();
    let right_first = lambda * upper_tail(lambda, right - 1).exp();
    let left_first = (left as f64) * left_mass;
    let steps = usize::try_from(right).map_err(|_| "uniformization window overflow")?;
    let first = usize::try_from(left).map_err(|_| "uniformization window overflow")?;
    // Fox–Glynn: weights by the ratio recurrence from the mode inside the
    // window, normalized over the window; no e^{−Λs} underflow.
    reserve_solver_items::<f64>(work, 4 * n + (steps - first))?;
    let mode = (lambda.floor() as usize).clamp(first, steps - 1);
    let mut weights = vec![0.0; steps - first];
    weights[mode - first] = 1.0;
    for k in mode + 1..steps {
        weights[k - first] = weights[k - 1 - first] * lambda / k as f64;
    }
    for k in (first..mode).rev() {
        weights[k - first] = weights[k + 1 - first] * (k + 1) as f64 / lambda;
    }
    let window: f64 = weights.iter().sum();
    if !(window.is_finite() && window > 0.0) {
        return Err("Fox–Glynn window weights are not finite".into());
    }
    for weight in &mut weights {
        *weight /= window;
    }
    let mut g = initial.to_vec();
    let mut w = vec![0.0; n];
    let (mut g_next, mut w_next) = (vec![0.0; n], vec![0.0; n]);
    let mut probability = vec![0.0; n];
    let mut price = vec![0.0; n];
    for step in 0..steps {
        if step >= first {
            let weight = weights[step - first];
            for i in 0..n {
                probability[i] += weight * g[i];
                price[i] += weight * w[i];
            }
        }
        work.charge(rows.column.len() + n)?;
        for i in 0..n {
            let (start, end) = (rows.row_start[i], rows.row_start[i + 1]);
            let stay = 1.0 + rows.diagonal[i] / uniform;
            let mut moved_g = stay * g[i];
            let mut moved_w = stay * w[i];
            let mut tilted = tilt.diagonal[i] * g[i];
            for entry in start..end {
                let j = rows.column[entry];
                moved_g += rows.rate[entry] / uniform * g[j];
                moved_w += rows.rate[entry] / uniform * w[j];
                tilted += tilt.value[entry] * g[j];
            }
            g_next[i] = moved_g;
            w_next[i] = moved_w + tilted / uniform;
        }
        std::mem::swap(&mut g, &mut g_next);
        std::mem::swap(&mut w, &mut w_next);
    }
    let rounding = 4.0 * f64::EPSILON * (steps as f64 + 1.0);
    // The window-normalized weights exceed the true Poisson weights by the
    // factor 1/(1 − ε), ε the excluded mass: their excess is ε in total.
    let excluded = left_mass + right_mass;
    let probability_error = initial_norm * (2.0 * excluded + rounding);
    let price_error = tilt_norm / uniform * initial_norm
        * (left_first + right_first + excluded * steps as f64 + rounding * steps as f64);
    if !(probability_error.is_finite() && price_error.is_finite()) {
        return Err("T/C uniformization error overflow".into());
    }
    Ok(TiltedMoments { probability, price, probability_error, price_error })
}

#[cfg(test)]
pub(crate) mod tests_support {
    use super::*;

    pub(crate) fn base() -> ModelState {
        tests::base()
    }

    pub(crate) fn economics(contract: &crate::contracts::Contract) -> RowEconomics<'static> {
        tests::economics(contract, &OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use joint_fill::tests::test_contract;

    fn constraints() -> OperatingConstraints {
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
            official_mark_exact_atoms: Some(mark.exact_atoms().unwrap()),
            time: 0,
            orders: [None; 2],
            pending: [None; 2],
            deferred: [None; 2],
            awaiting_receipt: [None; 2],
            sent_ns: [None; 2],
            unreported: [None; 2],
            fills: [0; 2],
            inventory: 0,
            booked_funding: None,
            trading_cash_change: joint_fill::TradingCashChange::default(),
        };
        ModelState { core, phase: [0; 2] }
    }

    fn order(id: u64, price_ticks: i64, remaining: u64) -> joint_fill::Order {
        joint_fill::Order { key: OrderKey { id, generation: 1 }, price_ticks, ahead: 0, remaining }
    }

    struct Wait;
    impl ReactivePolicy for Wait {
        fn react(&self, _: &Observable) -> Result<Vec<Change>> {
            Ok(Vec::new())
        }
    }

    struct Law(Box<dyn Fn(&ModelState) -> Result<Vec<PredictedEvent>>>);
    impl EventLaw for Law {
        fn predict(&self, state: &ModelState, out: &mut Vec<PredictedEvent>, _: &mut dyn SolverWork) -> Result<()> {
            out.extend((self.0)(state)?);
            Ok(())
        }
    }

    fn mark(probability: f64, changes: Vec<Change>, observed: bool) -> JointMark {
        JointMark { probability, changes, condition: 0, phase: None, observed }
    }

    fn execution(side: usize, id: u64, price_atoms: i64, lots: u64) -> Change {
        Change::Execution { side, key: OrderKey { id, generation: 1 }, price_atoms, lots }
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

    fn state_of(leaf: &Leaf) -> ModelState {
        leaf.points()[0].0
    }

    fn successor_mass(rows: &JointRows, from: usize, to: usize) -> f64 {
        (rows.row_start[from]..rows.row_start[from + 1])
            .find(|&entry| rows.column[entry] == to).map_or(0.0, |entry| rows.rate[entry])
    }

    /// §8: L = [−λ λ; 0 0], g₀ = (0, 1): P(filled by s) = 1 − e^{−λs}.
    #[test]
    fn single_fill_chain_matches_the_exponential_law() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let lambda = 2.5;
        let mut start = base();
        start.core.orders[0] = Some(order(1, 100, 1));
        let law = Law(Box::new(move |state: &ModelState| Ok(if state.core.orders[0].is_some() {
            vec![PredictedEvent { rate: lambda, marks: vec![mark(1.0, vec![execution(0, 1, 100, 1)], true)] }]
        } else {
            Vec::new()
        })));
        let mut representatives = Representatives::default();
        let counting = Counting { side: 0, generation: OrderKey { id: 1, generation: 1 }, cap: 1 };
        representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.diagonal, vec![-lambda, 0.0]);
        let filled: Vec<f64> = representatives.leaves.iter().map(|leaf| f64::from(state_of(leaf).core.fills[0] >= 1)).collect();
        // 400 s gives Λs = 1000: e^{−Λs} underflows; the window weights do not.
        for seconds in [0.0, 0.1, 0.4, 1.0, 3.0, 400.0] {
            let moments = uniformized_moments(&rows, &filled, seconds, 1e-12, &mut usize::MAX.clone()).unwrap();
            let exact = 1.0 - (-lambda * seconds).exp();
            assert!((moments.probability[0] - exact).abs() <= moments.probability_error + 1e-12, "{seconds} {moments:?}");
            assert!(moments.probability_error < 1e-10);
        }
        // The same rows through the one value propagation (§5.1), with the
        // reward set aside: G = 1{filled} gives the centered fill law.
        let mut unrewarded = rows.clone();
        for reward in &mut unrewarded.reward {
            *reward = Interval::point(0.0);
        }
        let nodes = [0.1, 1.0, 3.0];
        let segment = crate::control::value::Segment {
            rows: &unrewarded, terminal: &filled, terminal_span_error: 0.0, terminal_available: None, nodes: &nodes, budget: 1e-11, laziness: 1.0,
        };
        let values = crate::control::value::evaluate(&segment, &mut usize::MAX.clone()).unwrap();
        let open_leaf = 0;
        let filled_leaf = 1;
        for node in &values.nodes {
            let gap = node.values[filled_leaf] - node.values[open_leaf];
            assert!((gap - (-lambda * node.seconds).exp()).abs() <= node.span_error + 1e-15, "{node:?}");
        }
        // The fill earns X − p less the fee on the reward rate: X = 100.5.
        let fill_profit = rows.components[0].profit;
        assert!(fill_profit.upper < lambda * 0.5 && fill_profit.lower > 0.0, "{fill_profit:?}");
    }

    /// §8: the tilted generator. A two-state chain with a real self-loop
    /// price mark: w(s) equals the θ-derivative of e^{s(L+θL¹)} g₀.
    #[test]
    fn tilted_block_matches_the_derivative_of_the_tilted_exponential() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let (fill_rate, jump_rate) = (1.5, 0.8);
        let mut start = base();
        start.core.orders[0] = Some(order(1, 99, 1));
        // A real self-loop: X moves up a tick (bid and ask), the order stays.
        let law = Law(Box::new(move |state: &ModelState| {
            let mut events = vec![PredictedEvent {
                rate: jump_rate,
                marks: vec![
                    mark(0.5, vec![Change::EconomicBbo(Some([101, 102]))], true),
                    mark(0.5, vec![Change::EconomicBbo(Some([100, 101]))], true),
                ],
            }];
            if state.core.orders[0].is_some() {
                events.push(PredictedEvent { rate: fill_rate, marks: vec![mark(1.0, vec![
                    execution(0, 1, 99, 1), Change::EconomicBbo(Some([99, 100])),
                ], true)] });
            }
            Ok(events)
        }));
        let mut representatives = Representatives::default();
        let counting = Counting { side: 0, generation: OrderKey { id: 1, generation: 1 }, cap: 1 };
        representatives.add_exposure(start, 1.0, 1).unwrap();
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, Some(counting), &mut usize::MAX.clone()).unwrap();
        let n = rows.len();
        let tilt = rows.tilt.clone().unwrap();
        let initial: Vec<f64> = representatives.leaves.iter().map(|leaf| f64::from(state_of(leaf).core.fills[0] >= 1)).collect();
        let seconds = 0.7;
        let moments = uniformized_moments(&rows, &initial, seconds, 1e-13, &mut usize::MAX.clone()).unwrap();
        // Dense e^{sA} by Taylor series for A = L + θL¹.
        let dense = |theta: f64| -> Vec<f64> {
            let mut a = vec![0.0; n * n];
            for i in 0..n {
                a[i * n + i] = rows.diagonal[i] + theta * tilt.diagonal[i];
                for entry in rows.row_start[i]..rows.row_start[i + 1] {
                    a[i * n + rows.column[entry]] += rows.rate[entry] + theta * tilt.value[entry];
                }
            }
            let mut term = initial.clone();
            let mut sum = initial.clone();
            for k in 1..200 {
                let mut next = vec![0.0; n];
                for i in 0..n {
                    for j in 0..n {
                        next[i] += a[i * n + j] * term[j] * seconds / k as f64;
                    }
                }
                term = next;
                for i in 0..n {
                    sum[i] += term[i];
                }
            }
            sum
        };
        let h = 1e-5;
        let (up, down) = (dense(h), dense(-h));
        for i in 0..n {
            let derivative = (up[i] - down[i]) / (2.0 * h);
            assert!((moments.price[i] - derivative).abs() < 1e-7 + moments.price_error, "{i} {} {derivative}", moments.price[i]);
        }
        // The X moves that keep the class are real self-loops: their
        // increments sit on the diagonal of L¹ (virtual moves carry none).
        assert!(tilt.diagonal.iter().any(|&value| value != 0.0));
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
                    changes.push(execution(0, 1, 100, 1));
                }
                if ka > 0 {
                    changes.push(execution(1, 2, 101, 1));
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
                    vec![PredictedEvent { rate: 2.0, marks: vec![mark(1.0, vec![execution(0, 1, 100, 1)], observed)] }]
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

    /// Hard projection: a split class reads the leaf whose box contains
    /// the successor; the points move with their features, and a split
    /// that leaves a part without points or outside the box is refused.
    #[test]
    fn split_leaves_partition_their_class() {
        let mut representatives = Representatives::default();
        let mut near = base();
        near.core.orders[0] = Some(order(1, 100, 1));
        let mut far = near;
        far.core.orders[0] = Some(joint_fill::Order { ahead: 8, ..order(1, 100, 1) });
        let first = representatives.add_exposure(near, 1.0, 1).unwrap();
        assert_eq!(representatives.add_exposure(far, 2.0, 1).unwrap(), first);
        let second = representatives.split(first, 6, 4.0, 1).unwrap();
        assert_eq!(representatives.leaves[first].points(), vec![(near, 1.0)]);
        assert_eq!(representatives.leaves[second].points(), vec![(far, 2.0)]);
        let mut probe = near;
        probe.core.orders[0] = Some(joint_fill::Order { ahead: 3, ..order(1, 100, 1) });
        assert!(matches!(representatives.project(&probe, 1).unwrap(), Projection::Leaf(leaf) if leaf == first));
        probe.core.orders[0] = Some(joint_fill::Order { ahead: 5, ..order(1, 100, 1) });
        assert!(matches!(representatives.project(&probe, 1).unwrap(), Projection::Leaf(leaf) if leaf == second));
        assert!(representatives.split(first, 6, 5.0, 1).is_err());
        assert!(representatives.split(first, 6, 2.0, 1).is_err());
    }

    fn walk_state(k: i64) -> ModelState {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100 + k, 101 + k]);
        state
    }

    /// §8: a 21-state neighbour walk aggregated into 7 leaves of 3 states.
    /// Each leaf centre's ±1 moves stay inside its leaf, so centre-built
    /// rows would freeze the price; the flow rows keep all 12 directed
    /// crossings at the boundary points' share of the rate.
    #[test]
    fn flow_aggregation_keeps_every_boundary_crossing() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let (up, down) = (1.0, 2.0);
        let law = Law(Box::new(move |state: &ModelState| {
            let bid = state.core.economic_bbo_atoms.unwrap()[0];
            let k = bid - 100;
            let mut events = Vec::new();
            if k < 20 {
                events.push(PredictedEvent { rate: up, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([bid + 1, bid + 2]))], true)] });
            }
            if k > 0 {
                events.push(PredictedEvent { rate: down, marks: vec![mark(1.0, vec![Change::EconomicBbo(Some([bid - 1, bid]))], true)] });
            }
            Ok(events)
        }));
        let mut representatives = Representatives::default();
        for k in 0..21 {
            representatives.add_exposure(walk_state(k), 1.0, 1).unwrap();
        }
        let mut current = 0;
        for cut in 1..7 {
            current = representatives.split(current, 0, 100.0 + 3.0 * f64::from(cut), 1).unwrap();
        }
        assert_eq!(representatives.leaves.len(), 7);
        let rows = build_rows(&mut representatives, &law, &Wait, &economics, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(rows.column.len(), 12);
        for leaf in 0..7 {
            assert_eq!(rows.status[leaf], RowStatus::Built);
            let upward = if leaf < 6 { up / 3.0 } else { 0.0 };
            let downward = if leaf > 0 { down / 3.0 } else { 0.0 };
            if leaf < 6 {
                assert!((successor_mass(&rows, leaf, leaf + 1) - upward).abs() < 1e-15);
            }
            if leaf > 0 {
                assert!((successor_mass(&rows, leaf, leaf - 1) - downward).abs() < 1e-15);
            }
            assert!((rows.diagonal[leaf] + upward + downward).abs() < 1e-15);
            // A centre-built row reads only the middle point, whose moves stay.
            let centre = walk_state(3 * leaf as i64 + 1);
            assert!(matches!(representatives.project(&centre, 1).unwrap(), Projection::Leaf(own) if own == leaf));
            let mut moved = centre;
            moved.core.economic_bbo_atoms = Some([101 + 3 * leaf as i64 + 1, 102 + 3 * leaf as i64 + 1]);
            assert!(matches!(representatives.project(&moved, 1).unwrap(), Projection::Leaf(own) if own == leaf));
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
                    mark(fill, vec![execution(0, 1, 100, 1)], true),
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
        // The filled leaf is reached only: its point weight is the arrival flux.
        assert_eq!(representatives.leaves[filled].points().len(), 1);
        assert!((representatives.leaves[filled].points()[0].1 - exact).abs() < 1e-15);
    }

    /// A reached leaf's row is weighted by the flux arriving at its
    /// points: arrivals 1 and 3 into points whose exits to another
    /// condition leaf run at 2 and 6 give the aggregated exit
    /// (1·2 + 3·6)/4 = 5.
    #[test]
    fn reached_leaves_weight_points_by_arrival_flux() {
        let contract = test_contract();
        let economics = economics(&contract, &constraints());
        let exit = |rate: f64| PredictedEvent { rate, marks: vec![JointMark {
            probability: 1.0, changes: Vec::new(), condition: 1, phase: None, observed: true,
        }] };
        let law = Law(Box::new(move |state: &ModelState| {
            let bid = state.core.economic_bbo_atoms.unwrap()[0];
            Ok(match (state.core.market, state.core.inventory, bid) {
                (0, 0, _) => vec![
                    PredictedEvent { rate: 1.0, marks: vec![mark(1.0, vec![execution(0, 1, 100, 1)], true)] },
                    PredictedEvent { rate: 3.0, marks: vec![mark(1.0, vec![
                        execution(0, 1, 100, 1), Change::EconomicBbo(Some([101, 102])),
                    ], true)] },
                ],
                (0, 1, 100) => vec![exit(2.0)],
                (0, 1, 101) => vec![exit(6.0)],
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
        let points = representatives.leaves[reached].points();
        let weights: Vec<f64> = points.iter().map(|(_, weight)| *weight).collect();
        assert_eq!(weights, vec![1.0, 3.0]);
        assert_eq!(successor_mass(&rows, 0, reached), 4.0);
        assert_eq!(successor_mass(&rows, reached, after), 5.0);
        assert_eq!(rows.diagonal[reached], -5.0);
        assert!(rows.status.iter().all(|status| *status == RowStatus::Built));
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
        effected.core.apply_change([0; 2], Change::Apply {
            side: 0,
            command: 9,
            effect: joint_fill::Effect::Replace(joint_fill::Order { key: OrderKey { id: 3, generation: 1 }, price_ticks: 99, ahead: 4, remaining: 1 }),
        }).unwrap();
        assert!(effected.core.orders[0].is_some() && effected.core.awaiting_receipt[0].is_some());
        assert_eq!(Observable::of(&posted), Observable::of(&effected));
    }
}
