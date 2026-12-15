//! Stream complete legal joint plans in stable order, Keep first.
//! Each inventory compares a candidate to its own baseline. The live
//! search may return the first strictly positive certified lower bound,
//! leaving the remaining ranking explicitly open. A full enumeration
//! retains the largest positive lower bound among valued plans.
//!
//! Staged cash shifts both moments before utility. Each plan carries
//! its own interval and TV error. Only equal conditional payoffs from
//! one reader may cancel common uncertainty in the paired difference.
//! Quota, mandate and current legality are checked independently.

use super::interval::Interval;
use super::inventory::SolverWork;
use super::kernel::generator::{ModelState, Observable};
use super::kernel::joint_fill::{Change, CommandKind};
use super::pipeline::{CommandPhases, StageCut, Staged, core_cut_state};
use super::publication::{ReleasedTable, ValueRead};
use super::reference::{CandidateDomain, Domain, RelativeCommand, materialize};
use super::select::{Candidate, CandidateKind, CandidateLabelStyle, ControlInputs, JointLeg, OmissionCode};
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};

/// The laws a decision stages with, shared by the release exposure and
/// the decision itself.
pub(crate) struct DecisionLaw<'a> {
    pub hints: super::sizing::Hints,
    pub service: &'a super::model::ConditionalServiceLaw,
    pub phases: &'a CommandPhases<'a>,
    /// The cut's public condition leaf (`pipeline::cut_condition`).
    pub condition: usize,
    pub domain: Domain<'a>,
}

/// score(plan, cut, release) (§1): Q(a) = Σ w_a V and what bounds
/// its numerical error.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlanValue {
    source: Option<std::sync::Arc<()>>,
    probability_tv: f64,
    common: super::publication::CommonRead,
    q: Interval,
    /// Staged total variation times the reachable utility oscillation.
    truncation: f64,
}

fn score_published(staged: &Staged, reader: &super::publication::ReleasedReader<'_>) -> Result<PlanValue> {
    score_read(staged, reader.read_with_wealth(&staged.states, staged.error != 0.0 && !staged.support_only))
}

pub(crate) fn score_read(staged: &Staged, result: Result<ValueRead>) -> Result<PlanValue> {
    let mut read = result?;
    if staged.support_only && staged.error > 0.0 {
        // TV bounds changes of expectation by TV * oscillation on the
        // common support. Every staged branch has strictly positive mass.
        // Unrelated inventory rows cannot be reached by a recoupling.
        let atoms = &read.common.atoms;
        if atoms.len() != staged.states.len() {
            return Err("Unknown: incomplete staged support".into());
        }
        let range = atoms.iter().map(|a| a.utility).reduce(Interval::hull)
            .ok_or("Unknown: empty staged support")?;
        read.span = Interval::point(range.upper).sub(Interval::point(range.lower))?.upper;
    }
    // An exact conditional law does not depend on any cross-row span.
    let truncation = if staged.error == 0.0 { 0.0 } else {
        Interval::point(staged.error).scale(read.span)?.upper
    };
    if !(truncation.is_finite() && truncation >= 0.0) {
        return Err("Unknown: numerically unresolved: invalid staged utility error".into());
    }
    let source = staged.source.clone().filter(|_| staged.states.len() == read.common.atoms.len());
    Ok(PlanValue { source, probability_tv: staged.error, common: read.common, q: read.value, truncation })
}

fn coupled_difference(left: &[super::publication::Payoff], right: &[super::publication::Payoff])
    -> Result<Option<Interval>>
{
    // Monotone transport within physical keys. Match only guaranteed
    // mass, then charge the entire remaining interval independently.
    // Each subtraction exhausts at least one lower endpoint.
    let zero = Interval::point(0.0);
    let mut out = zero;
    let mut matched = false;
    let (mut a, mut b) = (left.iter().copied(), right.iter().copied());
    let (mut x, mut y) = (a.next(), b.next());
    while let (Some(l), Some(r)) = (&mut x, &mut y) {
        let order = l.row.cmp(&r.row);
        if order.is_eq() {
            let mass = l.mass.lower.min(r.mass.lower);
            if mass > 0.0 {
                let delta = if l.cash == r.cash && l.cash.lower == l.cash.upper
                    && l.wealth == r.wealth && l.wealth.lower == l.wealth.upper {
                    zero
                } else {
                    super::local::paired_seconds(l.second, r.second, l.cash.sub(r.cash)?, l.wealth, r.wealth)?
                };
                out = out.add(delta.scale(mass)?)?;
                matched = true;
                l.mass = l.mass.sub(Interval::point(mass))?.max(zero);
                r.mass = r.mass.sub(Interval::point(mass))?.max(zero);
            }
        }
        let advance_left = order.is_lt() || (order.is_eq() && l.mass.lower == 0.0);
        let advance_right = order.is_gt() || (order.is_eq() && r.mass.lower == 0.0);
        if advance_left {
            out = out.add(l.utility.mul(l.mass)?)?;
            x = a.next();
        }
        if advance_right {
            out = out.sub(r.utility.mul(r.mass)?)?;
            y = b.next();
        }
    }
    if !matched { return Ok(None); }
    for l in x.into_iter().chain(a) { out = out.add(l.utility.mul(l.mass)?)?; }
    for r in y.into_iter().chain(b) { out = out.sub(r.utility.mul(r.mass)?)?; }
    Ok(Some(out))
}

/// A send changes the physical row even if it has not yet affected the
/// market. Integrate conditional differences on the original cut instead
/// of paying twice for the same unidentified queue/phase dependence.
/// This couples only the shared past. Distinct future laws retain both
/// conditional enclosures, even if their numerical moments happen to agree.
fn cut_difference(plan: &PlanValue, keep: &PlanValue) -> Result<Option<Interval>> {
    let (Some(a), Some(b)) = (&plan.source, &keep.source) else { return Ok(None) };
    let (left, right) = (&plan.common.atoms, &keep.common.atoms);
    if !std::sync::Arc::ptr_eq(a,b) || !std::sync::Arc::ptr_eq(&plan.common.scope, &keep.common.scope)
        || left.len() != right.len() || left.is_empty() { return Ok(None); }
    let mut sum = Interval::point(0.);
    let mut support: Option<Interval> = None;
    for (i, slot) in left.iter().enumerate() {
        let x = &left[slot.by_origin];
        let y = &right[right[i].by_origin];
        if x.origin != i || y.origin != i || x.mass != y.mass { return Ok(None); }
        let mut delta = x.utility.sub(y.utility)?;
        if x.row == y.row {
            let paired = if x.cash == y.cash && x.wealth == y.wealth
                && x.cash.lower == x.cash.upper && x.wealth.lower == x.wealth.upper {
                Interval::point(0.)
            } else {
                super::local::paired_seconds(x.second, y.second, x.cash.sub(y.cash)?, x.wealth, y.wealth)?
            };
            delta = Interval::new(delta.lower.max(paired.lower),delta.upper.min(paired.upper))?;
        }
        support = Some(support.map_or(delta, |s| s.hull(delta)));
        sum = sum.add(x.mass.mul(delta)?)?;
    }
    let hull = support.ok_or("empty common support")?;
    let radius = Interval::point(hull.upper).sub(Interval::point(hull.lower))?
        .scale(plan.probability_tv.max(keep.probability_tv))?.upper;
    let range = sum.add(Interval::new(-radius,radius)?)?;
    Ok(Some(Interval::new(range.lower.max(hull.lower),range.upper.min(hull.upper))?))
}

/// Keep both outward utility endpoints through subtraction. On shared
/// physical rows intersect with the coupled difference before applying
/// the two staged TV bounds exactly once.
pub(crate) fn advantage(plan: &PlanValue, baseline: &PlanValue) -> Result<(f64, f64)> {
    let mut range = plan.q.sub(baseline.q)?;
    let (a, b) = (&plan.common, &baseline.common);
    if std::sync::Arc::ptr_eq(&a.scope, &b.scope)
        && let Some(paired) = coupled_difference(&a.atoms, &b.atoms)?
    {
        range = Interval::new(range.lower.max(paired.lower), range.upper.min(paired.upper))?;
    }
    let tv = Interval::point(plan.truncation).add(Interval::point(baseline.truncation))?.upper;
    let mut range = range.add(Interval::new(-tv, tv)?)?;
    if let Some(delta) = cut_difference(plan, baseline)? {
        range = Interval::new(range.lower.max(delta.lower), range.upper.min(delta.upper))?;
    }
    center_radius(range)
}

/// One valued plan.
#[derive(Clone, Debug)]
pub(crate) struct Valued {
    pub candidate: Candidate,
    /// A(a) and ε(a) against a0 (0 and 0 for a0 itself).
    pub advantage: f64,
    pub error: f64,
}

impl Valued {
    /// B(a) = A(a) − ε(a).
    pub(crate) fn bound(&self) -> f64 {
        advantage_interval(self).map_or(f64::NEG_INFINITY, |v| v.lower)
    }
}
/// What became of one side's passive prices in the enumeration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SideCoverage {
    /// Passive prices with a law in the legal domain.
    pub prices: u32,
    /// Prices with no legal size (venue minimum, mandate capacity or
    /// inventory room).
    pub no_legal_quantity: u32,
    /// Prices whose every legal size was valued as a one-sided plan.
    pub valued: u32,
    /// Prices with a legal size the enumeration did not reach.
    pub uncovered: u32,
    /// Prices with a size the quote gate, request quota or reachable
    /// lattice refused at the cut.
    pub refused: u32,
    /// Legal prices inside the covered book without a queue law on the
    /// side: outside the covered domain.
    pub lawless: u32,
    /// Sizes the venue and mandate admit above the inventory room.
    pub sizes_beyond_room: u64,
    /// Deepest distance with a law, in ticks. Intermediate distances may be missing:
    /// deeper legal prices are outside the covered domain.
    pub covered_depth_ticks: u64,
}

/// Coverage of the direct enumeration (§6.1 "evaluated/eligible/uncovered
/// counts"). Plan counts saturate at u64::MAX.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub next_post: Option<usize>,
    /// Plans of the covered legal domain: Keep, one-sided, non-crossing pairs.
    pub plans: u64,
    /// Plans the enumeration reached (valued or omitted with a reason).
    pub visited: u64,
    pub bounded: u64,
    pub valued: u64,
    /// Two-sided plans of the domain, and of them valued.
    pub pairs: u64,
    pub pairs_valued: u64,
    /// Plans the quote gate, request quota, mandate or reachable lattice
    /// refused; of them, those the request windows refused at the cut.
    pub refused: u64,
    pub quota_refused: u64,
    /// Bid (0) and ask (1), as every side index of the decision.
    pub sides: [SideCoverage; 2],
}

/// Passes of the release over each exposed branch after the enumeration
/// (`publication::build`): the ordinary generator, the disposal
/// generator, the boundary certification, the moment propagation and the
/// publication of the row: one visit's measured cost each. A count of the
/// pipeline's stages, not a tuning; the reservation is re-estimated from
/// sparse costs once the generator exists.
const RELEASE_PASSES_PER_BRANCH: u128 = 5;

#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    /// The baseline first.
    pub valued: Vec<Valued>,
    pub omitted: Vec<(Candidate, String)>,
    /// Index of the first certified positive plan, or None to keep the baseline.
    pub choice: Option<usize>,
    /// The resource that ended the enumeration before every plan was
    /// visited: the plans valued before it keep their B.
    pub search_ended: Option<String>,
    pub coverage: Coverage,
    /// Aggregates over every plan valued or omitted, retained or not
    /// (a streaming selection keeps only the baseline and the current
    /// best in `valued` and the first omission of each kind in `omitted`).
    pub valued_count: usize,
    pub omitted_count: usize,
    /// The largest A + ε of a valued plan other than the baseline and the
    /// choice: the winner's ranking is unproven when it reaches B*.
    pub runner_up_upper: f64,
    /// Some plan with A + ε > 0 ≥ B (numerically unresolved), and per side
    /// such a plan posting on it (ask, bid in reporting order).
    pub numerical_unresolved: bool,
    pub numerical_unresolved_posts: [bool; 2],
    /// Some omission was an Unknown (model unidentified).
    pub model_unidentified: bool,
    /// Streaming: the staged law at the first cut of the baseline and of
    /// the retained best, so the decision's consumers read the law it was
    /// valued on instead of staging the same plan at the same cut again.
    pub baseline_states: Option<Vec<super::pipeline::Branch>>,
    pub best_states: Option<Vec<super::pipeline::Branch>>,
}

/// Heap bytes a retained candidate owns beyond its own size.
fn candidate_heap_bytes(candidate: &Candidate) -> usize {
    let legs = match &candidate.kind {
        CandidateKind::Joint { legs } => legs.capacity() * std::mem::size_of::<JointLeg>(),
        _ => 0,
    };
    legs + candidate.plan.commands.capacity() * std::mem::size_of::<Command>()
}

/// Admit the next growth of a retained search result and the heap it
/// owns (`extra` bytes) before retaining it.
fn reserve_selection_entry<T>(entries: &mut Vec<T>, extra: usize, work: &mut dyn SolverWork) -> Result<()> {
    if entries.len() == entries.capacity() {
        let capacity = entries.capacity().checked_mul(2).unwrap_or(usize::MAX).max(4);
        super::inventory::grow_buffer(work, entries, capacity, "retained search results")?;
    }
    work.reserve(extra)
}

/// Whether `work` has run out: its units or its time.
fn exhausted(work: &dyn SolverWork) -> bool {
    work.remaining() == 0 || work.time_left().is_some_and(|left| left.is_zero())
}

/// The Core plan of a relative plan at the cut: model Send changes mapped
/// to Core commands with fresh Core order and command identities.
fn core_plan(cut: &ControlInputs<'_>, changes: &[Change], work: &mut dyn SolverWork) -> Result<Candidate> {
    super::inventory::reserve_solver_buffers(work, &[
        (changes.len(), std::mem::size_of::<Command>()), (changes.len(), std::mem::size_of::<JointLeg>()),
    ])?;
    let mut commands = Vec::with_capacity(changes.len());
    let mut legs = Vec::with_capacity(changes.len());
    let mut order_id = cut.next_order_id;
    let mut command_id = cut.next_command_id;
    let mut risk_increasing = false;
    for change in changes {
        let Change::Send { side, command } = *change else {
            return Err("a decision plan holds only command sends".into());
        };
        let core_side: i8 = if side == 0 { 1 } else { -1 };
        let (action, leg) = match command.kind {
            CommandKind::Post => {
                let requested = command.replacement.ok_or("a Post without its order")?;
                let lots = i64::try_from(requested.lots).map_err(|_| "Post lots overflow")?;
                let key = OrderKey { id: order_id, generation: 0 };
                order_id = order_id.checked_add(1).ok_or("order identity overflow")?;
                risk_increasing = true;
                (
                    Action::Post { key, side: core_side, price: requested.price_ticks, lots },
                    JointLeg::Post { side: core_side, price_ticks: requested.price_ticks, lots },
                )
            }
            CommandKind::Cancel => (Action::Cancel { key: command.key }, JointLeg::Cancel { order_id: command.key.id }),
            CommandKind::Amend { previous_generation } => {
                let requested = command.replacement.ok_or("an Amend without its order")?;
                let order = working_order(cut, command.key.id, previous_generation)?;
                let remaining = i64::try_from(requested.lots).map_err(|_| "Amend lots overflow")?;
                let total_lots = remaining.checked_add(order.filled_lots).ok_or("Amend total overflow")?;
                risk_increasing = true;
                (
                    Action::Amend {
                        key: OrderKey { id: command.key.id, generation: previous_generation },
                        new_generation: command.key.generation,
                        price: requested.price_ticks,
                        total_lots,
                    },
                    JointLeg::Amend { order_id: command.key.id, price_ticks: requested.price_ticks, total_lots },
                )
            }
            CommandKind::Reduce => return Err("a protective reduction is not an economic decision".into()),
        };
        commands.push(Command { id: command_id, action });
        command_id = command_id.checked_add(1).ok_or("command identity overflow")?;
        legs.push(leg);
    }
    Ok(Candidate {
        label_style: CandidateLabelStyle::Action,
        kind: CandidateKind::Joint { legs },
        plan: Plan { commands },
        risk_increasing,
    })
}

fn working_order<'a>(cut: &'a ControlInputs<'_>, id: u64, generation: u64) -> Result<&'a super::execution::OrderBelief> {
    cut.orders.iter()
        .find(|order| order.order_id == id && order.generation == generation)
        .ok_or_else(|| "an amendment names no Core order generation".into())
}

/// Whether the cut's request windows admit a plan sent now: their
/// remaining admissions per operation (§6.1 request quota;
/// `ControlInputs::admitted`, Unknown when the windows cannot be read).
fn quota_admits(cut: &ControlInputs<'_>, plan: &Plan) -> Result<bool> {
    use super::model::CommandOperation;
    for operation in [CommandOperation::Post, CommandOperation::Cancel, CommandOperation::Amend] {
        let count = plan.commands.iter().filter(|command| matches!(
            (&command.action, operation),
            (Action::Post { .. }, CommandOperation::Post)
                | (Action::Cancel { .. }, CommandOperation::Cancel)
                | (Action::Amend { .. }, CommandOperation::Amend)
        )).count() as u64;
        if count > 0 && count > cut.admitted(operation)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether the mandate permits a plan's commands: the Amend and Cancel
/// permissions (no economic Reduce). Sizes and capacities are the
/// enumeration's (`cut_domain`); the engine's quote gate checks the rest
/// through `legal`.
fn mandate_permits(cut: &ControlInputs<'_>, plan: &Plan) -> bool {
    plan.commands.iter().all(|command| match &command.action {
        Action::Post { .. } => true,
        Action::Amend { .. } => cut.amend_allowed,
        Action::Cancel { .. } => cut.cancel_allowed,
        Action::Reduce { .. } => false,
    })
}

/// One plan of the cut's enumeration: staged, or omitted with the reason.
enum StagedPlan {
    /// S_a at each cut of the support.
    Staged(Candidate, Vec<Staged>),
    /// Not legal at the cut: the support, quota, mandate or `legal`.
    Refused(Candidate, String),
    /// Legal, but its staging is Unknown under the law.
    Unvalued(Candidate, String),
}

impl StagedPlan {
    /// The candidate and reason of a plan not staged.
    fn omitted(self) -> std::result::Result<(Candidate, String), (Candidate, Vec<Staged>)> {
        match self {
            Self::Refused(candidate, reason) | Self::Unvalued(candidate, reason) => Ok((candidate, reason)),
            Self::Staged(candidate, staged) => Err((candidate, staged)),
        }
    }
}

/// The observable state and legal domain of a cut under a law (the
/// enumeration's domain, `CandidateDomain::of` with the cut's sizes).
/// Also returns the lots each side's working order has filled.
fn cut_domain(cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, work: &mut dyn SolverWork) -> Result<(Observable, CandidateDomain, [u64; 2])> {
    let (mut core, _) = core_cut_state(cut)?;
    core.market = law.condition;
    let observed = Observable::of(&ModelState::normalized(core, [0; 2]));
    // The protective reduction has its own slot in core_cut_state. Its
    // remaining or filled lots never authorize an ordinary amendment.
    let working = [1i8, -1].map(|side| cut.orders.iter()
        .find(|order| order.side == side && !order.reduce_only && order.resting && order.remaining_lots > 0));
    let filled = working.map(|order| order.map_or(0, |order| order.filled_lots.max(0) as u64));
    let remaining = working.map(|order| order.map_or(0, |order| order.remaining_lots.max(0) as u64));
    // The venue bounds total lots. An amendment requests remaining lots,
    // so subtract fills from both limits and add capacity to the live remainder.
    let sizes = |side: usize, price_ticks: i64, amend: bool| -> Result<(u64, u64)> {
        let price_atoms = price_ticks.checked_mul(cut.tick_atoms).ok_or("reference command price overflow")?;
        let least = u64::try_from(cut.contract.minimum_post_lots(price_atoms)?)
            .map_err(|_| "negative venue minimum lots")?.max(1);
        let most = u64::try_from(cut.contract.limits.max_quantity / cut.contract.units().lot)
            .map_err(|_| "negative venue maximum lots")?;
        let capacity = if side == 0 { cut.bid_lots } else { cut.ask_lots };
        let capacity = capacity.map_or(0, |lots| lots.max(0) as u64);
        if amend {
            return Ok((
                least.saturating_sub(filled[side]).max(1),
                remaining[side].saturating_add(capacity).min(most.saturating_sub(filled[side])),
            ));
        }
        Ok((least, capacity.min(most)))
    };
    let mut domain = CandidateDomain::of(&observed, &law.domain, cut.tick_atoms, sizes, work)?;
    domain.ask_first = cut.ask_first;
    // The fitted service probability can jump at exact order quantities.
    // Locate the closest supported grid point on either side in logarithmic
    // work. All other quantities remain in the lazy enumeration.
    for (index, side) in domain.sides.iter_mut().enumerate() {
        let Some(level) = side.levels.iter().find(|l| l.improve_ticks == 0 && l.minimum <= l.maximum) else { continue };
        side.hint = law.hints.single[index].clamp(level.minimum, level.maximum);
        let rows = &law.service.rows;
        let split = rows.partition_point(|r| {
            let c = r.condition;
            (c.side,c.distance_ticks,c.order_lots) < (index,0,side.hint)
        });
        side.service_points = [split.checked_sub(1),Some(split)].map(|at| {
            at.and_then(|i| rows.get(i)).map(|r| r.condition)
                .filter(|c| c.side == index && c.distance_ticks == 0
                    && (level.minimum..=level.maximum).contains(&c.order_lots))
                .map_or(0, |c| c.order_lots)
        });
    }
    if cut.inventory_lots != 0 {
        domain.sides[usize::from(cut.inventory_lots > 0)].flatten_lots = cut.inventory_lots.unsigned_abs();
    }
    Ok((observed, domain, filled))
}

/// Per side, per level of the domain: legal sizes, and the one-sided plans
/// reached, valued and refused.
#[derive(Clone, Copy, Default)]
struct LevelCount {
    sizes: u64,
    reached: u64,
    valued: u64,
    refused: u64,
}

struct LevelTally {
    counts: [Vec<LevelCount>; 2],
}

impl LevelTally {
    fn new(domain: &CandidateDomain, work: &mut dyn SolverWork) -> Result<Self> {
        let mut counts: [Vec<LevelCount>; 2] = Default::default();
        for (side, levels) in counts.iter_mut().enumerate() {
            let source = &domain.sides[side].levels;
            super::inventory::reserve_solver_items::<LevelCount>(work, source.len())?;
            levels.try_reserve_exact(source.len()).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: coverage"))?;
            levels.extend(source.iter().map(|level| LevelCount { sizes: level.sizes(), ..LevelCount::default() }));
        }
        Ok(Self { counts })
    }

    fn level(&mut self, domain: &CandidateDomain, plan: &[RelativeCommand]) -> Option<&mut LevelCount> {
        let [command] = plan else { return None };
        let (side, improve) = match *command {
            RelativeCommand::Post { side, improve_ticks, .. } | RelativeCommand::Amend { side, improve_ticks, .. } => (side, improve_ticks),
            RelativeCommand::Cancel { .. } => return None,
        };
        let index = domain.sides[side].level_index(improve)?;
        self.counts[side].get_mut(index)
    }

    fn coverage(&self, domain: &CandidateDomain, coverage: &mut Coverage) {
        for (side, levels) in self.counts.iter().enumerate() {
            let out = &mut coverage.sides[side];
            let source = &domain.sides[side];
            out.lawless = source.lawless_prices;
            out.sizes_beyond_room = source.sizes_beyond_room;
            out.covered_depth_ticks = source.covered_depth_ticks;
            for count in levels {
                out.prices += 1;
                if count.sizes == 0 {
                    out.no_legal_quantity += 1;
                } else if count.valued == count.sizes {
                    out.valued += 1;
                }
                if count.reached < count.sizes {
                    out.uncovered += 1;
                }
                if count.refused > 0 {
                    out.refused += 1;
                }
            }
        }
    }
}

/// The previous decision's winner as a relative plan at this observation
/// (final design "联合报价搜索" "仍相容上一赢家"): each Post at the same absolute price and
/// lots on its side; each Cancel or Amend of the same Core order, still
/// working here, an Amend at the same absolute price with the
/// replacement's remaining lots (its total less what the order has
/// filled, `filled`). An Amend whose order already rests at its price and
/// total is in effect: that side keeps (no command). None when a leg names
/// no order working here, a price or size does not map, or no command is
/// left; whether the domain holds the plan is `for_each_from`'s.
pub(crate) fn previous_plan(
    observed: &Observable, filled: [u64; 2], winner: &Candidate, tick_atoms: i64,
) -> Option<Vec<RelativeCommand>> {
    let CandidateKind::Joint { legs } = &winner.kind else { return None };
    let best = super::reference::best_ticks(observed, tick_atoms).ok()?;
    let inside = |side: usize, price_ticks: i64| if side == 0 { price_ticks - best[0] } else { best[1] - price_ticks };
    let working = |order_id: u64| (0..2).find(|&side| observed.orders[side].is_some_and(|order| order.key.id == order_id));
    let mut plan = Vec::with_capacity(legs.len());
    for leg in legs {
        match *leg {
            JointLeg::Post { side, price_ticks, lots } => {
                let side = match side { 1 => 0, -1 => 1, _ => return None };
                plan.push(RelativeCommand::Post { side, improve_ticks: inside(side, price_ticks), lots: u64::try_from(lots).ok()? });
            }
            JointLeg::Cancel { order_id } => plan.push(RelativeCommand::Cancel { side: working(order_id)? }),
            JointLeg::Amend { order_id, price_ticks, total_lots } => {
                let side = working(order_id)?;
                let order = observed.orders[side]?;
                let lots = u64::try_from(total_lots).ok()?.checked_sub(filled[side]).filter(|&lots| lots > 0)?;
                if order.price_ticks == price_ticks && order.remaining == lots {
                    continue;
                }
                plan.push(RelativeCommand::Amend { side, improve_ticks: inside(side, price_ticks), lots });
            }
        }
    }
    plan.sort_by_key(|command| command.side());
    (!plan.is_empty()).then_some(plan)
}

/// Every legal joint plan at the cut, staged one at a time at each cut of
/// `cuts` (the inventories of the unbooked support, all else equal) and
/// handed to `visit` in the search priority of
/// `CandidateDomain::for_each_from` (the baseline first, then `previous`,
/// the last decision's winner, where still compatible, and the reference
/// plan of `known` at this observation; a plan whose staging is Unknown
/// at any of them, or that is not legal at every one, is omitted with the
/// reason; the baseline's Unknown is the decision's). `visit` tells
/// whether the plan was valued. Returns the resource that ended the
/// enumeration early, if one did (the plans visited before it stand), and
/// the coverage. The baseline must be visited.
///
/// `send_now`: the plans are commands sent at this cut (the live
/// decision), so the cut's request windows bound them and must be
/// readable (else the decision is Unknown). The release's exposure and
/// its own-cut decision describe states later cuts
/// read, whose windows are not this cut's: final design §4.1 makes the quota a
/// resource state, a coordinate the state does not carry yet, so they are
/// neither bounded by this instant's quota nor need its windows readable.
fn visit_staged(
    cursor: &mut [u64; 4],
    cuts: &[ControlInputs<'_>], law: &DecisionLaw<'_>, known: Option<&ReleasedTable>, previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    send_now: bool, work: &mut dyn SolverWork,
    stop: &std::cell::Cell<Option<&'static str>>,
    region_dominated: &std::cell::Cell<bool>,
    pending_dominated: &std::cell::Cell<[bool; 2]>,
    visit: &mut dyn FnMut(StagedPlan, &[RelativeCommand], &[StageCut], &mut dyn SolverWork) -> Result<bool>,
) -> Result<(Option<String>, Coverage)> {
    let cut = cuts.first().ok_or("a decision needs a cut")?;
    if send_now && let Err(reason) = &cut.request_windows {
        return Err(format!("Unknown: request windows unavailable at the decision cut: {reason}"));
    }
    let tick = cut.tick_atoms;
    let (observed, domain, filled) = cut_domain(cut, law, work)?;
    // The previous winner still compatible here, then the release's
    // ranked proposal at this observation: visited right after the
    // baseline (final design "联合报价搜索", `CandidateDomain::for_each_from`).
    let previous = previous.and_then(|winner| previous_plan(&observed, filled, winner, tick));
    let building_release = known.is_none();
    // For a delayed Post, price and lots must survive in the staged
    // pending slot. Check the released range before expanding FIFO and
    // phase products. Absence is Unknown, never a dominance proof.
    let post_ranges = known.filter(|t| send_now && t.rolling
        && law.phases.waits_for_answer(CommandKind::Post)
        && (t.rows.len() as u128) < domain.count()).map(|table| table.post_ranges()).transpose()?;
    // The pre-ranked proposal is only an ordering hint. Reconstruct it
    // relative to today's touch, under all inventory and quota checks.
    let proposal = known.map(|t| t.proposal.as_slice()).unwrap_or(&[]);
    // The other inventories of the support: a plan must be legal at each.
    super::inventory::reserve_solver_items::<CandidateDomain>(work, cuts.len() - 1)?;
    let others = cuts[1..].iter()
        .map(|other| cut_domain(other, law, work).map(|(_, domain, _)| domain))
        .collect::<Result<Vec<_>>>()?;
    let plans = domain.count();
    let mut coverage = Coverage {
        plans: u64::try_from(plans).unwrap_or(u64::MAX),
        pairs: u64::try_from(plans.saturating_sub(1).saturating_sub(domain.sides[0].count())
            .saturating_sub(domain.sides[1].count())).unwrap_or(u64::MAX),
        ..Coverage::default()
    };
    // Only the synchronous paths report per-price coverage.
    let mut tally = send_now.then(|| LevelTally::new(&domain, work)).transpose()?;
    // a0: Keep with an obligation at the cut, Wait without one.
    let baseline_style = if cut.orders.iter().any(|order| order.remaining_lots > 0) || !cut.pending.is_empty() {
        CandidateLabelStyle::Keep
    } else {
        CandidateLabelStyle::Wait
    };
    super::inventory::reserve_solver_items::<StageCut>(work, cuts.len())?;
    let stage_cuts = cuts.iter().map(|cut| StageCut::new(cut, law.condition, law.phases, work)).collect::<Result<Vec<_>>>()?;
    let mut keep_visited = false;
    let mut ended = None;
    let search_refused = work.refusals();
    // If the first profitable singleton always ended a fresh scan, a
    // profitable two-sided plan would never reach the reader. Start a
    // fresh flat book with the joint proposal; resume the cursor normally.
    let joint = [0,1].map(|side| {
        let d = &domain.sides[side];
        let lots = law.hints.joint.and_then(|joint| d.levels.iter()
            .find(|l| l.improve_ticks == 0 && l.minimum <= l.maximum)
            .map(|l| joint[side].clamp(l.minimum,l.maximum))).unwrap_or(d.hint);
        RelativeCommand::Post { side, improve_ticks: 0, lots }
    });
    let seed_joint = *cursor == [0;4] && cut.post_cursor.is_none()
        && matches!(baseline_style, CandidateLabelStyle::Wait)
        && cut.inventory_lots == 0 && domain.sides.iter().all(|s| s.hint > 0);
    let prior = [previous.as_deref().unwrap_or(&[]),
        if seed_joint { joint.as_slice() } else { &[] }, proposal];
    let bounded_plans = std::cell::Cell::new(0_u64);
    let enumeration_started = std::time::Instant::now();
    let enumeration_work = work.remaining();
    let mut exposed_branches = 0usize;
    let fixed_leg_dominated = |command: RelativeCommand| {
        if !pending_dominated.get()[command.side()] { return false; }
        let kind = match command {
            RelativeCommand::Cancel { .. } => CommandKind::Cancel,
            RelativeCommand::Post { .. } => CommandKind::Post,
            RelativeCommand::Amend { .. } => CommandKind::Amend { previous_generation: 0 },
        };
        law.phases.waits_for_answer(kind)
    };
    let mut stage_one = |plan: &[RelativeCommand], work: &mut dyn SolverWork| -> Result<()> {
        // Only release construction has no table. Reserve a measured
        // visit per exposed branch for each of the ordinary and disposal
        // graphs, certification, propagation and publication. Re-estimate
        // with actual sparse costs once the generator is available.
        if building_release && keep_visited && coverage.valued > 1 {
            let visits = coverage.visited.max(1) as u128;
            let future = (exposed_branches as u128).saturating_mul(RELEASE_PASSES_PER_BRANCH).saturating_add(1);
            let spent = enumeration_work.saturating_sub(work.remaining()) as u128;
            if work.remaining() as u128 <= spent.saturating_mul(future).div_ceil(visits)
                || work.time_left().is_some_and(|left| left.as_nanos() <=
                    enumeration_started.elapsed().as_nanos().saturating_mul(future).div_ceil(visits))
            {
                let reason = "Unknown: reserved remaining work for release propagation".to_string();
                ended = Some(reason.clone());
                return Err(reason);
            }
        }
        let plan_start = work.held_bytes();
        super::inventory::reserve_solver_items::<Change>(work, plan.len())?;
        let changes = materialize(&observed, plan, tick)?;
        let candidate = if changes.is_empty() {
            Candidate { label_style: baseline_style, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false }
        } else {
            core_plan(cut, &changes, work)?
        };
        let plan_bytes = work.held_bytes().saturating_sub(plan_start);
        let keep = candidate.plan.commands.is_empty();
        let omitted = if keep {
            None
        } else if !others.iter().all(|other| other.admits(plan)) {
            Some("not legal at every inventory of the unbooked support".to_string())
        } else if send_now && !quota_admits(cut, &candidate.plan)? {
            coverage.quota_refused = coverage.quota_refused.saturating_add(1);
            Some("the request windows do not admit the plan now".to_string())
        } else if !mandate_permits(cut, &candidate.plan) {
            Some("the mandate does not permit the plan's commands".to_string())
        } else {
            let refused = work.refusals();
            match legal(&candidate, work) {
                Ok(()) => None,
                // The check ran out of the decision's resources: the search
                // ends here (the plans valued before it stand), it is no
                // refusal of the plan.
                Err(reason) if exhausted(work) || work.refused_since(refused) => {
                    ended = Some(reason.clone());
                    return Err(reason);
                }
                Err(reason) => Some(reason),
            }
        };
        let refused_plan = omitted.is_some();
        let staging_start = work.held_bytes();
        let staged = match omitted {
            Some(reason) => StagedPlan::Refused(candidate, reason),
            None if post_ranges.is_some_and(|ranges| changes.iter().any(|change| {
                let Change::Send { side, command } = change else { return false };
                let (low, high, small, large) = ranges[*side];
                command.kind == CommandKind::Post && command.replacement.is_some_and(|r|
                    !(low..=high).contains(&r.price_ticks) || !(small..=large).contains(&r.lots))
            })) => StagedPlan::Unvalued(candidate, "Unknown: pending Post outside released price or size range".into()),
            None => {
                // Each request has its own final send check. Preserve original IDs.
                // No delivery is Keep. A venue rejection belongs to a sent leg.
                let deliveries: &[Option<usize>] = match candidate.plan.commands.len() {
                    0 | 1 => &[None],
                    2 => &[None, Some(0), Some(1)],
                    _ => return Err("more than two maker legs".into()),
                };
                let count = cuts.len().checked_mul(deliveries.len()).ok_or("delivery support overflow")?;
                super::inventory::reserve_solver_items::<Staged>(work, count)?;
                let mut all = Vec::with_capacity(count);
                let mut unknown = None;
                'inventory: for (stage_cut, cut) in stage_cuts.iter().zip(cuts) {
                    let sends = if keep { [None;2] } else { super::pipeline::plan_intents(cut,&candidate.plan)? };
                    for &only in deliveries {
                        let sent = only.map_or(sends, |leg| [sends[leg],None]);
                        let refused = work.refusals();
                        match stage_cut.stage_delivery(cut, sent, law.phases, work) {
                            Ok(mut staged) => {
                                for branch in &mut staged.states {
                                    let state = branch.state.without_transient();
                                    // Both publication and live reads use the generator's
                                    // zero-continuation representative for settled cash.
                                    // The branch retains its actual wealth and prior cash.
                                    // A Post, pending receipt or fill still needs its
                                    // exact queue, Mark and market coordinates.
                                    branch.state = if !state.print_exit && state.core.inventory == 0
                                        && state.core.settled()
                                    {
                                        super::terminal::disposal_continuation(state)
                                    } else {
                                        state
                                    };
                                }
                                all.push(staged);
                            }
                            Err(reason) if !keep && (exhausted(work) || work.refused_since(refused)) => {
                                ended = Some(reason.clone());
                                return Err(reason);
                            }
                            Err(reason) if reason.starts_with("Unknown") && !keep => {
                                unknown = Some(reason);
                                break 'inventory;
                            }
                            Err(reason) => return Err(reason),
                        }
                    }
                }
                match unknown {
                    Some(reason) => StagedPlan::Unvalued(candidate, reason),
                    None => StagedPlan::Staged(candidate, all),
                }
            }
        };
        drop(changes);
        let staging_bytes = work.held_bytes().saturating_sub(staging_start);
        let mut first_states = 0;
        if let StagedPlan::Staged(_, stages) = &staged {
            first_states = stages.first().map_or(0, |s| super::inventory::vec_heap(&s.states));
            for stage in stages {
                // Release construction retains the exposure. The live reader
                // retains Keep and admits other reads only while comparing.
                if building_release || keep {
                    super::inventory::reserve_solver_items::<super::publication::Payoff>(
                        work, stage.states.len(),
                    )?;
                }
                exposed_branches = exposed_branches.saturating_add(stage.states.len());
            }
        }
        let was_valued = visit(staged, plan, &stage_cuts, work)?;
        // A compatible winner runs ahead of the rotating domain. If it
        // alone consumed the prefix, the cursor would never advance.
        if building_release && stop.get() == Some(PREFIX_END) && previous.as_deref() == Some(plan) {
            stop.set(None);
        }
        // The visitor separately admits any retained Core plan. A live
        // streaming scan retains only Keep and its first positive winner.
        // Release construction retains every successfully staged law.
        work.release_scratch(plan_bytes);
        if !building_release || !was_valued {
            let kept = if keep || stop.get() == Some(POSITIVE_END) { first_states } else { 0 };
            work.release_scratch(staging_bytes.saturating_sub(kept));
        }
        // Count only a completed valuation or an explicit omission. A
        // resource refusal inside staging leaves this tuple uncovered.
        coverage.visited = coverage.visited.saturating_add(1);
        if refused_plan { coverage.refused = coverage.refused.saturating_add(1); }
        if let Some(level) = tally.as_mut().and_then(|tally| tally.level(&domain, plan)) {
            level.reached += 1;
            if refused_plan { level.refused += 1; }
        }
        keep_visited |= keep;
        if was_valued {
            coverage.valued = coverage.valued.saturating_add(1);
            if plan.len() == 2 {
                coverage.pairs_valued = coverage.pairs_valued.saturating_add(1);
            }
            if let Some(level) = tally.as_mut().and_then(|tally| tally.level(&domain, plan)) {
                level.valued += 1;
            }
        }
        Ok(())
    };
    let done = || stop.get().is_some() || region_dominated.get();
    // For a delayed Post from an empty book of our own, every positive
    // branch must preserve *all* submitted legs as pending replacements.
    // Canonicalization changes identifiers only. Invert the published
    // tuples instead of walking the legal bid × ask lattice. Never form
    // new pairs from different rows. Re-stage and recheck at today's cut.
    let sparse = known.filter(|_| post_ranges.is_some()
        && matches!(baseline_style, CandidateLabelStyle::Wait)
        && domain.sides.iter().all(|side| !side.cancel && !side.amend)
        && observed.in_flight.iter().all(Option::is_none)
        && observed.waiting.iter().all(Option::is_none));
    let mut next_post = None;
    let result = if let Some(table) = sparse {
        (|| -> Result<()> {
            work.charge(1)?;
            stage_one(&[], work)?;
            if done() { return Ok(()); }
            let best = super::reference::best_ticks(&observed, tick)?;
            let pairs = table.post_pairs()?;
            if pairs.is_empty() { return Ok(()); }
            let resume = cut.post_cursor.filter(|&i| i < pairs.len());
            let start = resume.unwrap_or(0);
            let mut completed = false;
            // Look up the hints directly. On resumption rotate through
            // all tuples instead, so a costly hint cannot starve the tail.
            let hints = prior.map(|plan| {
                if resume.is_some() || plan.is_empty() { return None; }
                let mut key = [None; 2];
                for &cmd in plan {
                    let RelativeCommand::Post { side, improve_ticks, lots } = cmd else { return None };
                    if side >= 2 || key[side].is_some() { return None; }
                    let price = if side == 0 { best[0].checked_add(improve_ticks)? }
                        else { best[1].checked_sub(improve_ticks)? };
                    key[side] = Some((price, lots));
                }
                pairs.binary_search(&key).ok()
            });
            let first = hints.iter().enumerate().filter_map(|(i,&index)|
                index.filter(|_| !hints[..i].contains(&index)));
            let rest = (start..pairs.len()).chain(0..start).filter(|i| !hints.contains(&Some(*i)));
            for i in first.chain(rest) {
                // Even the admission for the tuple can exhaust this
                // pass. Rotate on a second failure at the same cursor.
                next_post = Some(if !completed && resume == Some(i) { (i + 1) % pairs.len() } else { i });
                work.charge(1)?;
                let pair = pairs[i];
                let [bid, ask] = [0, 1].map(|side| {
                    let (price, lots) = pair[side]?;
                    let improve_ticks = if side == 0 { price.checked_sub(best[0])? }
                        else { best[1].checked_sub(price)? };
                    Some(RelativeCommand::Post { side, improve_ticks, lots })
                });
                if bid.is_some() != pair[0].is_some() || ask.is_some() != pair[1].is_some() { continue; }
                let Some(first) = bid.or(ask) else { continue };
                let commands = [first, ask.unwrap_or(first)];
                let plan = &commands[..1 + usize::from(bid.is_some() && ask.is_some())];
                if domain.admits(plan) && !domain.crosses(plan) {
                    stage_one(plan, work)?;
                    completed = true;
                    if done() { break; }
                }
            }
            Ok(())
        })()
    } else {
        domain.for_each_from_until(&prior, cursor, work, &done, &fixed_leg_dominated,
            &|count| bounded_plans.set(bounded_plans.get().saturating_add(u64::try_from(count).unwrap_or(u64::MAX))),
            &mut stage_one)
    };
    if result.is_err() { coverage.next_post = next_post; }
    if sparse.is_some() && result.is_ok() && !done() && coverage.visited < coverage.plans {
        stop.set(Some(UNSUPPORTED_POSTS));
    }
    if let Some(tally) = &tally {
        tally.coverage(&domain, &mut coverage);
    }
    coverage.bounded = bounded_plans.get();
    if result.is_ok() && region_dominated.get() {
        coverage.bounded = coverage.bounded.saturating_add(
            coverage.plans.saturating_sub(coverage.visited.saturating_add(coverage.bounded)),
        );
    }
    match result {
        Ok(()) => Ok((stop.get().map(String::from), coverage)),
        Err(reason) if keep_visited && (ended.is_some() || exhausted(work)
            || work.refused_since(search_refused)) => {
            // The search ends on its resources: the plans valued stand.
            work.recovered();
            Ok((Some(ended.unwrap_or(reason)), coverage))
        }
        Err(reason) => Err(reason),
    }
}

/// The decision exposure a release serves (`exposure`): the
/// post-submission states of the legal plans visited, and whether the
/// enumeration covered the whole domain.
#[derive(Clone, Debug, Default)]
pub(crate) struct Exposure {
    // Proposals only. Carry no score or permission into the live scan.
    pub proposals: Vec<Vec<RelativeCommand>>,
    /// The visited plans' staged laws: each plan/cut law enters the
    /// release's exposure with weight one (`Exposure::weighted`); the
    /// states are not copied a second time.
    pub baseline: Vec<Staged>,
    pub candidates: Vec<Vec<Staged>>,
    /// The hull of the visited branches' reconciled wealth: the wealth the
    /// release states its own row values at (None without any).
    pub wealth: Option<Interval>,
    /// The resource that ended the enumeration before every plan was
    /// visited. The plans not visited seed no row: a live decision reading
    /// one of their states finds it outside the released rows and omits
    /// the plan as Unknown (never valued by a guess).
    pub ended: Option<String>,
    /// Enumeration stopped on its resources, independently of whether
    /// a visited candidate also lacked evidence.
    pub interrupted: bool,
}

pub(crate) const PREFIX_END: &str = "Anytime: complete support prefix staged, remaining plans unvisited";
pub(crate) const UNSUPPORTED_POSTS: &str = "Unknown: delayed Post tuples outside released support";
pub(crate) const POSITIVE_END: &str = "Anytime: positive lower bound, global ranking incomplete";

/// Hints from an installed reader cannot certify the next release. Only
/// use them to choose what to compute. Missing evidence stays eligible.
#[derive(Clone, Copy, Default)]
struct Refinement {
    interval: Option<(f64, f64)>,
    read_ns: u64,
    volume: f64,
}

impl Refinement {
    fn priority(self, best: f64) -> f64 {
        match self.interval {
            Some((lo, hi)) if lo <= 0. && hi > best =>
                (hi - best) / self.read_ns.max(1) as f64,
            _ => 0.,
        }
    }
}

impl Exposure {
    /// Previous bounds schedule work only. Keep the leading complete
    /// candidate and promote a challenger whose sign or ranking is open.
    /// Every candidate is revalued under the current law after expansion.
    pub(crate) fn prioritize(&mut self, table: &ReleasedTable, now: u64, required: Option<f64>,
        work: &mut dyn SolverWork,
    ) -> Result<(bool, Option<usize>)> {
        super::inventory::with_workspace(work, |_| 0, |work| {
            let Ok(reader) = table.reader(now) else { return Ok((false, None)) };
            if self.candidates.is_empty() || self.baseline.is_empty() { return Ok((false, None)); }
            let cost = self.baseline.iter().chain(self.candidates.iter().flatten())
                .fold(0usize, |n,s| n.saturating_add(s.states.len()));
            // Hints may consume only work beyond the outstanding graph passes.
            let outstanding = (cost as u128).saturating_mul(RELEASE_PASSES_PER_BRANCH);
            if work.remaining() as u128 <= outstanding + cost as u128 { return Ok((false, None)); }
            work.charge(cost)?;
            let Ok(keep) = self.baseline.iter().map(|s| score_published(s, &reader)).collect::<Result<Vec<_>>>()
                else { return Ok((false, None)) };
            let before = work.refusals();
            if let Err(reason) = super::inventory::reserve_solver_items::<Refinement>(work, self.candidates.len()) {
                if work.refused_since(before) {
                    work.recovered();
                    return Ok((false, None));
                }
                return Err(reason);
            }
            let mut hints = Vec::with_capacity(self.candidates.len());
            let target = required.map(|r| reader.volume_target(r));
            for candidate in &self.candidates {
                let start = std::time::Instant::now();
                let interval = delivery_bounds(candidate, &keep,
                    |s,k| score_published(s, &reader).and_then(|p| advantage(&p,k)), |e| e).ok()
                    .and_then(|(a, e)| score_interval(a, e).ok())
                    .map(|v| (v.lower, v.upper));
                hints.push(Refinement {
                    interval, read_ns: u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX), volume: 0.,
                });
            }
            // Do not read notional at all when a positive proposal exists.
            if let Some(target) = target
                && work.remaining() as u128 > outstanding + cost as u128
                && !hints.iter().any(|h| h.interval.is_some_and(|(lo,_)| lo > 0.))
            {
                work.charge(cost)?;
                let Some(base) = self.baseline.iter().map(|s| reader.maker(s)).collect::<Option<Vec<_>>>()
                    else { return Ok(self.schedule(&hints)) };
                for (hint, candidate) in hints.iter_mut().zip(&self.candidates) {
                    if hint.priority(0.) == 0. || base.is_empty() || candidate.len() % base.len() != 0 { continue; }
                    let gain = candidate.iter().zip(base.iter().flat_map(|k| std::iter::repeat_n(k, candidate.len() / base.len()))).try_fold(f64::INFINITY, |gain, (s,k)| {
                        Some(gain.min(reader.maker(s)?.lower.min(target) - k.upper))
                    });
                    hint.volume = gain.unwrap_or(0.).max(0.) / hint.read_ns.max(1) as f64;
                }
            }
            Ok(self.schedule(&hints))
        })
    }

    fn schedule(&mut self, hints: &[Refinement]) -> (bool, Option<usize>) {
        debug_assert_eq!(self.candidates.len(), hints.len());
        debug_assert_eq!(self.proposals.len(), hints.len());
        let mut best = 0.;
        let mut leader = None;
        for (i,h) in hints.iter().enumerate() {
            if let Some((lo,_)) = h.interval && lo > best {
                best = lo;
                leader = Some(i);
            }
        }
        let mut priority = 0.;
        let mut next = None;
        let mut missing = None;
        let mut volume = 0.;
        let mut promoted = None;
        // An old nonpositive upper bound is not a certificate at this
        // cut. Reorder whole proposals without dropping any support.
        for (i, &h) in hints.iter().enumerate() {
            if h.interval.is_none() { missing.get_or_insert(i); }
            if h.priority(best) > priority {
                priority = h.priority(best);
                next = Some(i);
            }
            if best == 0. && h.volume > volume {
                promoted = Some(i);
                volume = h.volume;
            }
        }
        let economic = leader.or(next).or(missing);
        // Moving the economic leader to the front shifts every earlier
        // challenger one place back, including the old second proposal.
        let shifted = |i: usize| i + usize::from(economic.is_some_and(|e| i < e));
        let promoted = promoted.filter(|&i| Some(i) != economic && shifted(i) > 1);
        if let Some(i) = economic {
            self.candidates[..=i].rotate_right(1);
            self.proposals[..=i].rotate_right(1);
        }
        if let Some(i) = promoted {
            let shifted = shifted(i);
            self.candidates[1..=shifted].rotate_right(1);
            self.proposals[1..=shifted].rotate_right(1);
        }
        (leader.is_none() && priority > 0., promoted)
    }

    /// Each positive-mass branch of every staged law, baseline first, with
    /// its law's weight one normalized over that law's mass.
    pub(crate) fn weighted<'a>(baseline: &'a [Staged], candidates: &'a [Vec<Staged>])
        -> impl Iterator<Item = (ModelState, f64)> + 'a
    {
        baseline.iter().chain(candidates.iter().flatten()).flat_map(|stage| {
            let total: f64 = stage.states.iter().map(|branch| branch.mass).sum();
            stage.states.iter().filter(|branch| branch.mass > 0.0)
                .map(move |branch| (branch.state, branch.mass / total))
        })
    }

}

/// Exists only inside the synchronous read of one frozen cut. The release
/// worker must never carry executable identities into a later decision.
pub(crate) struct LocalScan {
    plans: Vec<Candidate>,
    selector: Selector,
    coverage: Coverage,
}

impl LocalScan {
    #[cfg(test)]
    pub(crate) fn staged_posts(stages: &[Staged]) -> Self {
        let mut scan = Self::new();
        for stage in stages {
            let mut plan = Plan::default();
            let mut legs = Vec::new();
            for (i, pending) in stage.states[0].state.core.pending.iter().enumerate() {
                let Some(post) = pending else { continue };
                assert_eq!(post.kind, CommandKind::Post);
                let order = post.replacement.unwrap();
                let side = if i == 0 { 1 } else { -1 };
                let lots = i64::try_from(order.lots).unwrap();
                legs.push(JointLeg::Post { side, price_ticks: order.price_ticks, lots });
                plan.commands.push(Command { id: post.id, action: Action::Post {
                    key: post.key, side, price: order.price_ticks, lots,
                }});
            }
            plan.validate().unwrap();
            let keep = plan.commands.is_empty();
            scan.plans.push(Candidate {
                label_style: if keep { CandidateLabelStyle::Wait } else { CandidateLabelStyle::Action },
                kind: if keep { CandidateKind::Keep } else { CandidateKind::Joint { legs } },
                plan, risk_increasing: !keep,
            });
        }
        scan.coverage.valued = stages.len() as u64;
        scan
    }

    pub(super) fn new() -> Self {
        Self { plans: Vec::new(), selector: Selector::new(), coverage: Coverage::default() }
    }

    pub(super) fn read(mut self, exposure: Exposure, table: &super::publication::OpeningCut,
        now: u64, work: &mut dyn SolverWork) -> Result<Selection> {
        if self.plans.len() != exposure.candidates.len() + 1 || exposure.baseline.is_empty() {
            return Err("Unknown: incomplete local exposure".into());
        }
        let reader = |stage: &Staged| table.read(stage, now);
        let staged_count = self.coverage.valued;
        let mut coverage = self.coverage;
        coverage.valued = 0;
        coverage.pairs_valued = 0;
        let mut ended = exposure.ended;
        let laws = std::iter::once(exposure.baseline).chain(exposure.candidates);
        for (candidate, staged) in self.plans.into_iter().zip(laws) {
            let pair = candidate.plan.commands.len() == 2;
            work.charge(staged.len())?;
            // Payoff arrays were admitted when the exposure was staged.
            if self.selector.read_staged(candidate, staged, &reader, true, work)? {
                coverage.valued += 1;
                coverage.pairs_valued += u64::from(pair);
            }
            if self.selector.selection.choice.is_some() {
                ended = Some(POSITIVE_END.into());
                break;
            }
        }
        // Price-level staging counts certify coverage only when every
        // staged plan actually received a value.
        if coverage.valued != staged_count {
            for side in &mut coverage.sides { side.valued = 0; }
        }
        Ok(self.selector.finish(ended, coverage))
    }
}

/// The decision exposure a release serves: the post-submission states of
/// every legal plan at each inventory, each conditional law with weight one. An
/// enumeration the resources end keeps the states of the plans it visited
/// and says so (`Exposure::ended`); one that visits no plan with a staged
/// law is the release's error.
/// Coverage order (final design "联合报价搜索"): the baseline Keep/Wait
/// first (always: the release reservation starts only after it), then the
/// previous winner where still compatible (`previous`), then the domain's
/// representative order, so the rows a decision needs most are published
/// before the work runs out.
pub(crate) fn exposure(
    prefix: usize, cursor: &mut [u64; 4], mut local: Option<&mut LocalScan>,
    cuts: &[ControlInputs<'_>], law: &DecisionLaw<'_>, previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>, work: &mut dyn SolverWork,
) -> Result<Exposure> {
    let mut exposed = 0usize;
    let mut baseline = Vec::new();
    let mut candidates = Vec::new();
    let mut proposals = Vec::new();
    let mut wealth: Option<Interval> = None;
    let mut unstaged = None;
    // Each authoritative cut contributes its complete conditional law
    // to scheduling, never a probability of that inventory. Live reads
    // compare each to Keep at that same cut and take the least bound.
    let send_now = local.is_some();
    let stop = std::cell::Cell::new(None);
    let (ended, coverage) = visit_staged(cursor, cuts, law, None, previous, legal, send_now, work, &stop, &false.into(), &[false; 2].into(), &mut |plan, relative, _, work| {
        let (candidate, staged) = match plan {
            StagedPlan::Staged(candidate, staged) => (candidate, staged),
            StagedPlan::Unvalued(candidate, reason) => {
                if let Some(scan) = local.as_deref_mut() { scan.selector.omit(candidate, reason.clone(), work)?; }
                unstaged.get_or_insert(reason);
                return Ok(false);
            }
            StagedPlan::Refused(candidate, reason) => {
                if let Some(scan) = local.as_deref_mut() { scan.selector.omit(candidate, reason, work)?; }
                return Ok(false);
            }
        };
        // Admit the whole plan before changing the shared exposure. A
        // late refusal must not leave orphan states, partial branch mass
        // or a wider wealth interval behind for the following solve.
        let keep = candidate.plan.commands.is_empty();
        if !keep {
            super::inventory::reserve_solver_items::<(Vec<Staged>, Vec<RelativeCommand>)>(work, 1)?;
            super::inventory::reserve_solver_items::<RelativeCommand>(work, relative.len())?;
        }
        for stage in &staged {
            let total: f64 = stage.states.iter().map(|branch| branch.mass).sum();
            if !(total.is_finite() && total > 0.0)
                || stage.states.iter().any(|branch| !branch.mass.is_finite() || branch.mass < 0.0)
            {
                return Err("release exposure needs a nonnegative state law".into());
            }
            for &branch in &stage.states {
                let super::pipeline::Branch { wealth: held, mass, .. } = branch;
                if mass > 0.0 {
                    if let Some(held) = held {
                        wealth = Some(wealth.map_or(held, |hull| hull.hull(held)));
                    }
                    exposed += 1;
                }
            }
        }
        if let Some(scan) = local.as_deref_mut() {
            reserve_selection_entry(&mut scan.plans, candidate_heap_bytes(&candidate), work)?;
            scan.plans.push(candidate);
        }
        if keep {
            baseline = staged;
        } else if !staged.is_empty() {
            candidates.push(staged);
            proposals.push(relative.to_vec());
            if !baseline.is_empty() && candidates.len() >= prefix {
                stop.set(Some(PREFIX_END));
            }
        }
        Ok(true)
    })?;
    // A prefix that ended exactly at the last tuple is complete.
    let ended = ended.filter(|_| coverage.visited < coverage.plans || coverage.plans == u64::MAX);
    let interrupted = ended.is_some();
    if let Some(scan) = local { scan.coverage = coverage; }
    let ended = ended.or(unstaged);
    if exposed == 0 {
        return Err(ended.unwrap_or_else(|| "Unknown: no legal plan at the cut has a staged law".into()));
    }
    Ok(Exposure { proposals, baseline, candidates, wealth, ended, interrupted })
}

/// Inventory-major, full delivery first. Delivery probabilities are
/// unidentified. Enclose each inventory's delivery outcomes before taking
/// the least advantage across possible unbooked inventory. No score buffer.
pub(super) fn delivery_bounds<T, K, E>(
    stages: &[T], baseline: &[K],
    mut pair: impl FnMut(&T, &K) -> std::result::Result<(f64, f64), E>,
    invalid: impl Fn(String) -> E,
) -> std::result::Result<(f64, f64), E> {
    let width = stages.len().checked_div(baseline.len()).unwrap_or(0);
    if !matches!(width, 1 | 3) || width * baseline.len() != stages.len() {
        return Err(invalid("incomplete delivery or inventory support".into()));
    }
    let mut least: Option<Interval> = None;
    for (group, keep) in stages.chunks_exact(width).zip(baseline) {
        let (a,e) = pair(&group[0], keep)?;
        let mut range = score_interval(a,e).map_err(&invalid)?;
        if stages.len() == 1 { return Ok((a,e)); }
        for stage in &group[1..] {
            let (a,e) = pair(stage, keep)?;
            range = range.hull(score_interval(a,e).map_err(&invalid)?);
        }
        least = Some(least.map_or(range, |prior| prior.min(range)));
    }
    center_radius(least.ok_or_else(|| invalid("empty inventory support".into()))?).map_err(invalid)
}

fn center_radius(range: Interval) -> Result<(f64, f64)> {
    let center = range.midpoint().clamp(range.lower, range.upper);
    let offset = range.sub(Interval::point(center))?;
    let radius = offset.upper.max(-offset.lower);
    score_interval(center, radius)?;
    Ok((center, radius))
}

/// Streams valued plans into a selection: the baseline first (its
/// Unknown is the decision's), every other plan's Unknown omits only that
/// plan (§2: a missing value marks only the actions that depend on it).
/// Values come one per inventory of the support, each against the
/// baseline at the same inventory.
struct Selector {
    selection: Selection,
    baseline: Vec<PlanValue>,
    baseline_seen: bool,
}

impl Selector {
    fn new() -> Self {
        Self {
            selection: Selection { runner_up_upper: f64::NEG_INFINITY, ..Selection::default() },
            baseline: Vec::new(), baseline_seen: false,
        }
    }

    fn note_unresolved(&mut self, candidate: &Candidate) {
        self.selection.numerical_unresolved = true;
        if let CandidateKind::Joint { legs } = &candidate.kind {
            for (index, side) in [-1i8, 1].into_iter().enumerate() {
                if legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: posted, .. } if *posted == side)) {
                    self.selection.numerical_unresolved_posts[index] = true;
                }
            }
        }
    }

    // All plans share the same inventory support. Their advantage is
    // the minimum over cuts, so one certified upper bound suffices.
    // Bound the full difference, including uncertainty of the baseline.
    fn region_dominated(&self, side: Option<usize>, cuts: &[StageCut], reader: &super::publication::ReleasedReader<'_>) -> bool {
        self.baseline.len() == cuts.len() && self.baseline.iter().zip(cuts).any(|(baseline, cut)| {
            let Some((wealth, error)) = cut.zero_reward_support() else { return false };
            if error != 0.0 { return false; }
            let Some(continuation) = reader.score_upper(side, wealth) else { return false };
            Interval::point(continuation).sub(baseline.q)
                .and_then(|v| v.add(Interval::point(baseline.truncation)))
                .is_ok_and(|bound| bound.upper <= 0.0)
        })
    }

    fn omit(&mut self, candidate: Candidate, reason: String, work: &mut dyn SolverWork) -> Result<()> {
        self.selection.omitted_count = self.selection.omitted_count.saturating_add(1);
        let code = OmissionCode::candidate(&reason);
        self.selection.model_unidentified |= code == OmissionCode::UnvaluedModel;
        if code == OmissionCode::NumericalUnresolved {
            self.note_unresolved(&candidate);
            self.selection.runner_up_upper = f64::INFINITY;
        }
        // Streaming: the first omission of each kind is the evidence.
        if self.selection.omitted.iter().any(|(_, held)| OmissionCode::candidate(held) == code) {
            return Ok(());
        }
        let extra = candidate_heap_bytes(&candidate) + reason.capacity();
        reserve_selection_entry(&mut self.selection.omitted, extra, work)?;
        self.selection.omitted.push((candidate, reason));
        Ok(())
    }

    fn read_staged(&mut self, candidate: Candidate, staged: Vec<Staged>,
        read: &impl Fn(&Staged) -> Result<ValueRead>, prepaid: bool,
        work: &mut dyn SolverWork) -> Result<bool> {
        let baseline = candidate.plan.commands.is_empty();
        let before = work.held_bytes();
        if !baseline && !prepaid {
            let slots = staged.iter().try_fold(0usize, |sum, s| sum.checked_add(s.states.len()))
                .ok_or("candidate payoff count overflow")?;
            super::inventory::reserve_solver_items::<super::publication::Payoff>(work, slots)?;
        }
        super::inventory::reserve_solver_items::<PlanValue>(work, staged.len())?;
        let scratch = work.held_bytes().saturating_sub(before);
        let mut cuts = Vec::with_capacity(staged.len());
        let mut unknown = None;
        for stage in &staged {
            match score_read(stage, read(stage)) {
                Ok(value) => cuts.push(value),
                Err(reason) if reason.starts_with("Unknown") => { unknown.get_or_insert(reason); }
                Err(reason) => return Err(reason),
            }
        }
        let valued = self.push_admitted(candidate, cuts, unknown, work, scratch)?;
        if baseline || self.selection.choice.is_some() {
            let first = staged.into_iter().next().map(|stage| stage.states);
            if baseline { self.selection.baseline_states = first; }
            else { self.selection.best_states = first; }
        }
        Ok(valued)
    }

    fn push_admitted(&mut self, candidate: Candidate, cuts: Vec<PlanValue>, unknown: Option<String>,
        work: &mut dyn SolverWork, scratch: u64) -> Result<bool> {
        let baseline = candidate.plan.commands.is_empty();
        if baseline {
            if self.baseline_seen {
                return Err("the baseline is valued twice".into());
            }
            if let Some(reason) = unknown {
                // The baseline's Unknown is the decision's.
                return Err(reason);
            }
            if cuts.is_empty() {
                return Err("the first candidate is not the baseline".into());
            }
            self.baseline_seen = true;
            self.baseline = cuts;
            // Self-comparison is a zero placeholder.
            reserve_selection_entry(&mut self.selection.valued, candidate_heap_bytes(&candidate), work)?;
            self.selection.valued.push(Valued { candidate, advantage: 0.0, error: 0.0 });
            self.selection.valued_count = self.selection.valued_count.saturating_add(1);
            return Ok(true);
        }
        if !self.baseline_seen {
            return Err("the first candidate is not the baseline".into());
        }
        // No intervening admissions since the candidate read. Drop the
        // common atoms before reserving either omission or winner storage.
        let comparison = if let Some(reason) = unknown {
            work.recovered();
            Err(reason)
        } else {
            delivery_bounds(&cuts, &self.baseline, advantage, |e| e)
                .map_err(|reason| format!("Unknown: numerically unresolved: {reason}"))
        };
        drop(cuts);
        work.release_scratch(scratch);
        let (advantage, error) = match comparison {
            Ok(bounds) => bounds,
            Err(reason) => {
                self.omit(candidate, reason, work)?;
                return Ok(false);
            }
        };
        // The first positive lower bound ends the scan. Only Keep and
        // the winning candidate survive it.
        let interval = score_interval(advantage, error)?;
        if interval.lower > 0.0 {
            reserve_selection_entry(&mut self.selection.valued, candidate_heap_bytes(&candidate), work)?;
            self.selection.choice = Some(self.selection.valued.len());
            self.selection.valued.push(Valued { candidate, advantage, error });
        } else {
            if interval.upper > 0.0 {
                self.note_unresolved(&candidate);
            }
            self.selection.runner_up_upper = self.selection.runner_up_upper.max(interval.upper);
        }
        self.selection.valued_count = self.selection.valued_count.saturating_add(1);
        Ok(true)
    }

    fn finish(mut self, search_ended: Option<String>, coverage: Coverage) -> Selection {
        self.selection.search_ended = search_ended;
        self.selection.coverage = coverage;
        self.selection
    }
}

/// Compare plans with Keep over the entire inventory support in stable proposal order.
pub(crate) fn decide_over_support(
    cuts: &[ControlInputs<'_>],
    law: &DecisionLaw<'_>,
    table: &ReleasedTable,
    previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    work: &mut dyn SolverWork,
) -> Result<Selection> {
    let cut = cuts.first().ok_or("a decision needs a cut")?;
    if cuts.iter().any(|other| other.tick_atoms != table.tick_atoms) {
        return Err("Unknown: the released value table uses another tick".into());
    }
    if cuts.iter().any(|other| other.now_ns != cut.now_ns) {
        return Err("the inventories of an unbooked support are cuts of different times".into());
    }
    let reader = table.reader(cut.now_ns)?;
    let mut selector = Selector::new();
    let region_dominated = std::cell::Cell::new(false);
    let pending_dominated = std::cell::Cell::new([false; 2]);
    let stop = std::cell::Cell::new(None);
    let (ended, coverage) = visit_staged(&mut table.search_start.unwrap_or_default(), cuts, law, Some(table), previous, legal, true, work, &stop, &region_dominated, &pending_dominated, &mut |plan, _, stage_cuts, work| {
        match plan.omitted() {
            Ok((candidate, reason)) => {
                selector.omit(candidate, reason, work)?;
                Ok(false)
            }
            Err((candidate, staged)) => {
                let baseline = candidate.plan.commands.is_empty();
                let valued = selector.read_staged(candidate, staged, &|s| reader.read_with_wealth(&s.states, s.error != 0. && !s.support_only), false, work)?;
                let won = selector.selection.choice.is_some();
                if won {
                    stop.set(Some(POSITIVE_END));
                } else if valued && baseline {
                    region_dominated.set(selector.region_dominated(None, stage_cuts, &reader));
                    pending_dominated.set([0, 1].map(|side| selector.region_dominated(Some(side), stage_cuts, &reader)));
                }
                Ok(valued)
            }
        }
    })?;
    Ok(selector.finish(ended, coverage))
}

/// The advantage interval of a valued plan as the decision records it.
pub(crate) fn advantage_interval(valued: &Valued) -> Result<Interval> {
    score_interval(valued.advantage, valued.error)
}

/// Use the same outward endpoints for scheduling, selection and the WAL.
pub(super) fn score_interval(center: f64, radius: f64) -> Result<Interval> {
    Interval::point(center).add(Interval::new(-radius, radius)?)
}

#[cfg(test)]
mod cut_tests {
    use super::*;
    use super::super::publication::{CommonRead, Payoff};
    use std::sync::Arc;

    #[test]
    fn unknown_delivery_retains_adverse_single_leg_even_with_positive_joint() {
        let stages = [0.008, -0.001, 0.002];
        let (a,e) = delivery_bounds(&stages,&[0.],|v,k| Ok((*v-*k,0.)),|e|e).unwrap();
        let envelope = score_interval(a,e).unwrap();
        assert!(envelope.contains(stages[0]) && envelope.contains(stages[1]));
        assert!(envelope.lower < 0. && envelope.upper > 0.);
    }

    fn plan(scope: &Arc<()>, source: &Arc<()>, swapped: bool, bonus: f64) -> PlanValue {
        // Same two latent queues. In the candidate their physical sort
        // order reverses. The common unknown law can be any mixture.
        let mut atoms = Vec::new();
        for i in 0..2 {
            let origin = if swapped { 1-i } else { i };
            let value = origin as f64 * 0.5 + bonus;
            atoms.push(Payoff { origin, by_origin: origin,
                row: i + 2 * usize::from(swapped), utility: Interval::point(value),
                cash: Interval::point(0.), second: Interval::point(4.),
                wealth: Interval::point(1.), mass: Interval::point(0.5) });
        }
        PlanValue { source: Some(source.clone()), probability_tv: 1.,
            common: CommonRead { scope: scope.clone(), atoms },
            q: Interval::point(0.25+bonus), truncation: 0.5 }
    }

    #[test]
    fn common_cut_cancels_only_shared_mixture_uncertainty() {
        let scope = Arc::new(());
        let source = Arc::new(());
        let keep = plan(&scope,&source,false,0.);
        for bonus in [0.125, -0.125, 0.] {
            let candidate = plan(&scope,&source,true,bonus);
            let (v,e) = advantage(&candidate,&keep).unwrap();
            let d = score_interval(v,e).unwrap();
            assert!(d.contains(bonus) && d.width() < 1e-12);
        }
        let other = plan(&scope,&Arc::new(()),true,0.125);
        assert!(cut_difference(&other,&keep).unwrap().is_none());
        let other = plan(&Arc::new(()),&source,true,0.125);
        assert!(cut_difference(&other,&keep).unwrap().is_none());
    }

    #[test]
    fn unmatched_future_and_mass_are_not_cancelled() {
        let scope = Arc::new(());
        let source = Arc::new(());
        let keep = plan(&scope,&source,false,0.);
        let mut candidate = plan(&scope,&source,true,0.);
        candidate.common.atoms[1].utility = Interval::new(-0.5,0.25).unwrap();
        let d = cut_difference(&candidate,&keep).unwrap().unwrap();
        assert!(d.contains(-0.5) && d.contains(0.25));
        candidate.common.atoms[0].mass = Interval::point(0.25);
        assert!(cut_difference(&candidate,&keep).unwrap().is_none());
    }
}
