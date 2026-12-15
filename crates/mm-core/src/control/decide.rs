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
use super::reference::{CandidateDomain, Domain, RelativeCommand, SizeRule, materialize};
use super::select::{Candidate, CandidateKind, CandidateLabelStyle, ControlInputs, JointLeg};
use super::value::action_difference_error;
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};

const EPS: f64 = f64::EPSILON;

/// The laws a decision stages with, shared by the release exposure and
/// the decision itself.
pub(crate) struct DecisionLaw<'a> {
    pub phases: &'a CommandPhases<'a>,
    /// The cut's public condition leaf (`pipeline::cut_condition`).
    pub condition: usize,
    pub domain: Domain<'a>,
}

/// score(plan, cut, release) (§1): Q(a) = Σ w_a V and what bounds
/// its numerical error.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlanValue {
    common: Option<super::publication::CommonRead>,
    pub q: f64,
    /// The projection weights of S_a on the table's rows.
    pub weights: Vec<(usize, f64)>,
    /// Span error of the values read (E_V).
    pub span_error: f64,
    /// The staged law's unresolved mass times the span of the values read.
    pub truncation: f64,
    /// Independent enclosure error of the branch utility reads.
    pub rounding: f64,
}

/// Branch cash has already shifted both moments before utility. A request
/// consumes quota but never adds a cash amount to dimensionless utility.
pub(crate) fn score(staged: &Staged, read: ValueRead) -> Result<PlanValue> {
    if staged.states.is_empty() {
        return Err("Unknown: economic plan has no staged state".into());
    }
    let q = read.value;
    // An exact staged law needs no bound on unrelated rows. In
    // particular 0 * infinity must not turn a finite read into NaN.
    let truncation = if staged.error == 0.0 { 0.0 } else { Interval::point(staged.error).scale(read.span)?.upper };
    if !(q.is_finite() && truncation.is_finite() && truncation >= 0.0) {
        return Err("Unknown: numerically unresolved: the plan's value is not finite".into());
    }
    Ok(PlanValue { common: read.common, q, weights: read.weights, span_error: read.span_error, truncation, rounding: 0.0 })
}

fn score_published(staged: &Staged, reader: &super::publication::ReleasedReader<'_>) -> Result<PlanValue> {
    score_read(staged, reader.read_with_wealth(&staged.states, staged.error != 0.0 && !staged.support_only))
}

pub(crate) fn score_read(staged: &Staged, result: Result<(ValueRead, f64)>) -> Result<PlanValue> {
    let (mut read, enclosure) = result?;
    if staged.support_only && staged.error > 0.0 {
        // TV bounds changes of expectation by TV * oscillation on the
        // common support. Every staged branch has strictly positive mass.
        // Unrelated inventory rows cannot be reached by a recoupling.
        let atoms = &read.common.as_ref().ok_or("Unknown: missing support reads")?.atoms;
        if atoms.len() != staged.states.len() {
            return Err("Unknown: incomplete staged support".into());
        }
        let range = atoms.iter().map(|a| a.utility).reduce(Interval::hull)
            .ok_or("Unknown: empty staged support")?;
        read.span = Interval::point(range.upper).sub(Interval::point(range.lower))?.upper;
    }
    let mut value = score(staged, read)?;
    value.rounding = enclosure;
    Ok(value)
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

/// A(a) = Q(a) − Q(a0) and ε_num(a, a0) (§2, §5.1: ‖w_a − w_0‖₁ E_V / 2
/// plus every other arithmetic bound of both reads), pure.
pub(crate) fn advantage(plan: &PlanValue, baseline: &PlanValue) -> Result<(f64, f64)> {
    let span_error = plan.span_error.max(baseline.span_error);
    let independent = Interval::point(plan.rounding).add(Interval::point(baseline.rounding))?.upper;
    let other = Interval::point(plan.truncation).add(Interval::point(baseline.truncation))?
        .add(Interval::point(independent))?
        .add(Interval::point(plan.q.abs()).add(Interval::point(baseline.q.abs()))?.scale(4.0 * EPS)?)?.upper;
    let error = action_difference_error(&plan.weights, &baseline.weights, span_error, other)?;
    let center = plan.q - baseline.q;
    if span_error == 0.0
        && let (Some(a), Some(b)) = (&plan.common, &baseline.common)
        && std::sync::Arc::ptr_eq(&a.scope, &b.scope)
        && let Some(bound) = coupled_difference(&a.atoms, &b.atoms)?
    {
        let tv = Interval::point(plan.truncation).add(Interval::point(baseline.truncation))?.upper;
        let paired = bound.add(Interval::new(-tv, tv)?)?;
        let ordinary = Interval::point(center).add(Interval::new(-error, error)?)?;
        let both = Interval::new(ordinary.lower.max(paired.lower), ordinary.upper.min(paired.upper))?;
        let mid = both.midpoint();
        let offset = both.sub(Interval::point(mid))?;
        return Ok((mid, offset.upper.max(-offset.lower)));
    }
    Ok((center, error))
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

    fn upper(&self) -> f64 {
        advantage_interval(self).map_or(f64::INFINITY, |v| v.upper)
    }
}

/// The selection rule of §2, shared by the live decision and the
/// release's reference reactions: given each candidate's (A, ε) against
/// the same baseline, in a stable legal order, the index of the first
/// candidate of the largest positive B = A − ε; None: the baseline stands.
/// Every B is computed before the largest is taken, so a candidate whose
/// error leaves its B nonpositive never blocks another's positive B; a
/// NaN B is never positive. Pure.
///
/// Ties of the largest B go to the earlier candidate in the search order
/// (`reference::CandidateDomain::for_each_from`): after the baseline, the
/// live decision visits the previous winner first where it is still
/// compatible (`previous_plan`), then the release proposal, so a tie keeps
/// the previous winner (§2 "并列按稳定合法顺序/保留现任处理"; final design "联合报价搜索"
/// "仍相容上一赢家与参考计划优先"). The order is a proposal priority,
/// never an economic threshold.
pub(crate) fn choose_by_advantage(items: impl IntoIterator<Item = (f64, f64)>) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (index, (advantage, error)) in items.into_iter().enumerate() {
        let Ok(interval) = score_interval(advantage, error) else { continue };
        let bound = interval.lower;
        if bound > 0.0 && best.is_none_or(|(_, top)| bound > top) {
            best = Some((index, bound));
        }
    }
    best.map(|(index, _)| index)
}

/// a* (§2) over the valued plans of a decision, the baseline at index 0
/// (`choose_by_advantage` over the plans after it).
pub(crate) fn choose(valued: &[Valued]) -> Option<usize> {
    choose_by_advantage(valued.iter().skip(1).map(|plan| (plan.advantage, plan.error))).map(|index| index + 1)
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
    /// Ticks behind the best through which the side's depth has a law:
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

/// Candidates not valued, with the reason.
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
    /// Index into `valued` of the largest positive B; None: the baseline.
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
    /// such a plan posting on it (bid, ask).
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
        let additional = capacity.checked_sub(entries.len()).ok_or("selection capacity overflow")?;
        super::inventory::reserve_solver_items::<T>(work, capacity)?;
        entries.try_reserve_exact(additional).map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: retained search results"))?;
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

/// The legal sizes at the cut (§6.1): the venue's least order at the price
/// (tick, lot, minimum quantity and notional, `Contract::minimum_post_lots`;
/// for an Amend the replacement's total, less the lots the order already
/// filled) and the mandate's Post capacity per side (for an Amend, added to
/// the order's remaining lots).
struct CutSizes<'a, 'b> {
    cut: &'a ControlInputs<'b>,
    /// Lots the working order of each side has filled, and its remaining.
    filled: [u64; 2],
    remaining: [u64; 2],
}

impl SizeRule for CutSizes<'_, '_> {
    /// The venue's rule (`release::VenueSizes`, the one the release's
    /// reference reactions use) narrowed by the cut: the mandate's Post
    /// capacity, and for an Amend the order's fills, which count in the
    /// venue's total (least and most both less what it filled).
    fn sizes(&self, side: usize, price_ticks: i64, amend: bool) -> Result<(u64, u64)> {
        let venue = super::release::VenueSizes { contract: self.cut.contract, tick_atoms: self.cut.tick_atoms };
        let (least, most) = venue.sizes(side, price_ticks, amend)?;
        let capacity = if side == 0 { self.cut.bid_lots } else { self.cut.ask_lots };
        let capacity = capacity.map_or(0, |lots| u64::try_from(lots.max(0)).unwrap_or(0));
        if amend {
            // The replacement may add the side's Post capacity to what the
            // order has left.
            let filled = self.filled[side];
            return Ok((
                least.saturating_sub(filled).max(1),
                self.remaining[side].saturating_add(capacity).min(most.saturating_sub(filled)),
            ));
        }
        Ok((least, capacity.min(most)))
    }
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
/// enumeration's (`CutSizes`); the engine's quote gate checks the rest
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
    let observed = Observable::of(&ModelState::normalized(core, [0; 2], None));
    // The protective reduction has its own slot in core_cut_state. Its
    // remaining or filled lots never authorize an ordinary amendment.
    let working = [1i8, -1].map(|side| cut.orders.iter()
        .find(|order| order.side == side && !order.reduce_only && order.resting && order.remaining_lots > 0));
    let filled = working.map(|order| order.map_or(0, |order| u64::try_from(order.filled_lots.max(0)).unwrap_or(0)));
    let remaining = working.map(|order| order.map_or(0, |order| u64::try_from(order.remaining_lots.max(0)).unwrap_or(0)));
    let domain = CandidateDomain::of(&observed, &law.domain, cut.tick_atoms, &CutSizes { cut, filled, remaining }, work)?;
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
    // Per-price coverage is reported by a decision (`LiveScanCoverage`);
    // a release's exposure enumeration reports none, so it keeps no tally.
    let mut tally = (!building_release).then(|| LevelTally::new(&domain, work)).transpose()?;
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
    let prior = [previous.as_deref().unwrap_or(&[]), proposal];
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
        super::inventory::reserve_solver_items::<Change>(work, plan.len())?;
        let changes = materialize(&observed, plan, tick)?;
        let candidate = if changes.is_empty() {
            Candidate { label_style: baseline_style, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false }
        } else {
            core_plan(cut, &changes, work)?
        };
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
        let staged = match omitted {
            Some(reason) => StagedPlan::Refused(candidate, reason),
            None if post_ranges.is_some_and(|ranges| changes.iter().any(|change| {
                let Change::Send { side, command } = change else { return false };
                let (low, high, small, large) = ranges[*side];
                command.kind == CommandKind::Post && command.replacement.is_some_and(|r|
                    !(low..=high).contains(&r.price_ticks) || !(small..=large).contains(&r.lots))
            })) => StagedPlan::Unvalued(candidate, "Unknown: pending Post outside released price or size range".into()),
            None => {
                super::inventory::reserve_solver_items::<Staged>(work, cuts.len())?;
                let mut all = Vec::with_capacity(cuts.len());
                let mut unknown = None;
                for (stage_cut, cut) in stage_cuts.iter().zip(cuts) {
                    let refused = work.refusals();
                    match stage_cut.stage(cut, (!keep).then_some(&candidate.plan), law.phases, work) {
                        Ok(mut staged) => {
                            for branch in &mut staged.states {
                                branch.state = branch.state.without_transient();
                            }
                            all.push(staged);
                        }
                        Err(reason) if !keep && (exhausted(work) || work.refused_since(refused)) => {
                            ended = Some(reason.clone());
                            return Err(reason);
                        }
                        Err(reason) if reason.starts_with("Unknown") && !keep => {
                            unknown = Some(reason);
                            break;
                        }
                        Err(reason) => return Err(reason),
                    }
                }
                match unknown {
                    Some(reason) => StagedPlan::Unvalued(candidate, reason),
                    None => StagedPlan::Staged(candidate, all),
                }
            }
        };
        if let StagedPlan::Staged(_, stages) = &staged {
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
            // Look up the two hints directly. On resumption rotate through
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
            let first = hints[0].into_iter().chain(hints[1].filter(|i| Some(*i) != hints[0]));
            let rest = (start..pairs.len()).chain(0..start).filter(|i| !hints.contains(&Some(*i)));
            for i in first.chain(rest) {
                next_post = Some(i);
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
                    // Retry a partially visited tuple with a fresh budget.
                    // If it alone exhausts that budget, rotate past it once.
                    if !completed && resume == Some(i) {
                        next_post = Some((i + 1) % pairs.len());
                    }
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
        prior_count: usize, same_rows: bool, work: &mut dyn SolverWork,
    ) -> Result<(bool, Option<usize>)> {
        let Ok(reader) = table.reader(now) else { return Ok((false, None)) };
        if self.candidates.is_empty() || self.baseline.is_empty() { return Ok((false, None)); }
        let cost = self.baseline.iter().chain(self.candidates.iter().flatten())
            .fold(0usize, |n,s| n.saturating_add(s.states.len()));
        if cost >= work.remaining() { return Ok((false, None)); }
        let volume_pass = required.is_some() && prior_count.max(1).ilog2() % 2 == 1
            && cost.saturating_mul(2) < work.remaining();
        work.charge(if volume_pass { cost.saturating_mul(2) } else { cost })?;
        let Ok(keep) = self.baseline.iter().map(|s| score_published(s, &reader)).collect::<Result<Vec<_>>>()
            else { return Ok((false, None)) };
        super::inventory::reserve_solver_items::<Refinement>(work, self.candidates.len())?;
        let mut hints = Vec::with_capacity(self.candidates.len());
        let target = required.filter(|_| volume_pass).map(|r| reader.volume_target(r));
        let mut bounds = Vec::with_capacity(keep.len());
        for candidate in &self.candidates {
            let start = std::time::Instant::now();
            bounds.clear();
            for (s,k) in candidate.iter().zip(&keep) {
                let Ok(pair) = score_published(s, &reader).and_then(|p| advantage(&p,k)) else { break };
                bounds.push(pair);
            }
            let interval = (bounds.len() == keep.len() && candidate.len() == keep.len())
                .then(|| least(&bounds).ok()).flatten()
                .and_then(|(a, e)| score_interval(a, e).ok())
                .map(|v| (v.lower, v.upper));
            hints.push(Refinement {
                interval, read_ns: u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX), volume: 0.,
            });
        }
        // Do not read notional at all when a positive proposal exists.
        if let Some(target) = target
            && !hints.iter().any(|h| h.interval.is_some_and(|(lo,_)| lo > 0.))
            && let Some(base) = self.baseline.iter().map(|s| reader.maker(s)).collect::<Option<Vec<_>>>()
        {
            for (hint, candidate) in hints.iter_mut().zip(&self.candidates) {
                if hint.priority(0.) == 0. || candidate.len() != base.len() { continue; }
                let gain = candidate.iter().zip(&base).try_fold(f64::INFINITY, |gain, (s,k)| {
                    Some(gain.min(reader.maker(s)?.lower.min(target) - k.upper))
                });
                hint.volume = gain.unwrap_or(0.).max(0.) / hint.read_ns.max(1) as f64;
            }
        }
        Ok(self.schedule(&hints, same_rows))
    }

    fn schedule(&mut self, hints: &[Refinement], same_rows: bool) -> (bool, Option<usize>) {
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
        let mut n = 0;
        for (i,&h) in hints.iter().enumerate() {
            // Defer only from this refinement graph. With no alternatives
            // keep one fresh comparison; a stale table never proves NoQuote.
            if same_rows && h.interval.is_some_and(|(_,hi)| hi <= 0.) { continue; }
            if h.interval.is_none() { missing.get_or_insert(n); }
            if h.priority(best) > priority {
                priority = h.priority(best);
                next = Some(n);
            }
            if best == 0. && h.volume > volume {
                promoted = Some(n);
                volume = h.volume;
            }
            if leader == Some(i) { leader = Some(n); }
            self.candidates.swap(i, n);
            self.proposals.swap(i, n);
            n += 1;
        }
        n = n.max(1).min(hints.len());
        if n < hints.len() {
            self.candidates.truncate(n);
            self.proposals.truncate(n);
            self.ended.get_or_insert_with(|| "Anytime: nonpositive alternatives deferred".into());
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

    /// The exposure as one aggregated point law, per state.
    #[cfg(test)]
    pub(crate) fn points(&self) -> Vec<(ModelState, f64)> {
        let mut points = std::collections::BTreeMap::<ModelState, f64>::new();
        for (state, weight) in Self::weighted(&self.baseline, &self.candidates) {
            *points.entry(state).or_insert(0.0) += weight;
        }
        points.into_iter().collect()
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
    prefix: usize, cursor: &mut [u64; 4],
    cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, previous: Option<&Candidate>,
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
    let (_, cuts) = super::select::inventory_cuts(cut, work)?;
    let stop = std::cell::Cell::new(None);
    let (ended, _) = visit_staged(cursor, &cuts, law, None, previous, legal, false, work, &stop, &false.into(), &[false; 2].into(), &mut |plan, relative, _, work| {
        let (candidate, staged) = match plan {
            StagedPlan::Staged(candidate, staged) => (candidate, staged),
            StagedPlan::Unvalued(_, reason) => {
                unstaged.get_or_insert(reason);
                return Ok(false);
            }
            _ => return Ok(false),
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
    let ended = ended.or(unstaged);
    if exposed == 0 {
        return Err(ended.unwrap_or_else(|| "Unknown: no legal plan at the cut has a staged law".into()));
    }
    Ok(Exposure { proposals, baseline, candidates, wealth, ended })
}

/// The least advantage interval over the inventories of an unbooked
/// support: an authoritative interval with no law in the economic model
/// (the possible fills of independent protective reductions), not a
/// conditional belief of the Trader, which `stage` integrates instead.
/// Its lower end is the least B, its upper end the least A + ε, returned
/// as (A, ε) whose B never exceeds the least B. One inventory keeps its
/// own (A, ε).
pub(crate) fn least(bounds: &[(f64, f64)]) -> Result<(f64, f64)> {
    let (&(a, e), rest) = bounds.split_first().ok_or("no valuation of the plan")?;
    let mut range = score_interval(a, e)?;
    if rest.is_empty() { return Ok((a, e)); }
    for &(center, radius) in rest {
        range = range.min(score_interval(center, radius)?);
    }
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
    incumbent: f64,
    baseline_seen: bool,
    /// Keep only the baseline, the current best and the aggregates (the
    /// live decision); otherwise every valued and omitted plan (a release's
    /// own-cut comparison reads them plan by plan).
    streaming: bool,
    /// The last `retain_valued` made its plan the retained best.
    replaced: bool,
}

impl Selector {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_retention(false)
    }

    fn with_retention(streaming: bool) -> Self {
        Self {
            selection: Selection { runner_up_upper: f64::NEG_INFINITY, ..Selection::default() },
            baseline: Vec::new(), incumbent: 0.0, baseline_seen: false, streaming, replaced: false,
        }
    }

    /// A valued plan after the baseline: aggregates, then retained in
    /// full or, streaming, only while it is the best by the rule of
    /// `finish` (the plan it displaces and every plan not retained count
    /// toward `runner_up_upper`).
    fn retain_valued(&mut self, valued: Valued, work: &mut dyn SolverWork) -> Result<()> {
        let unresolved = valued.upper() > 0.0 && valued.bound() <= 0.0;
        if unresolved {
            self.selection.numerical_unresolved = true;
            if let CandidateKind::Joint { legs } = &valued.candidate.kind {
                for (index, side) in [-1i8, 1].into_iter().enumerate() {
                    if legs.iter().any(|leg| matches!(leg, JointLeg::Post { side: posted, .. } if *posted == side)) {
                        self.selection.numerical_unresolved_posts[index] = true;
                    }
                }
            }
        }
        if !self.streaming {
            reserve_selection_entry(&mut self.selection.valued, candidate_heap_bytes(&valued.candidate), work)?;
            self.selection.valued.push(valued);
            return Ok(());
        }
        let better = match self.selection.valued.get(1) {
            Some(best) => valued.bound() > 0.0 && valued.bound() > best.bound(),
            None => valued.bound() > 0.0,
        };
        let upper = Valued::upper;
        self.replaced = better;
        if better {
            // A refusal here ends the scan but preserves the previous
            // winner and the exact staged states recorded alongside it.
            let bytes = candidate_heap_bytes(&valued.candidate);
            if let Some(best) = self.selection.valued.get_mut(1) {
                work.reserve(bytes)?;
                let displaced = std::mem::replace(best, valued);
                self.selection.runner_up_upper = self.selection.runner_up_upper.max(upper(&displaced));
            } else {
                reserve_selection_entry(&mut self.selection.valued, bytes, work)?;
                self.selection.valued.push(valued);
            }
        } else {
            self.selection.runner_up_upper = self.selection.runner_up_upper.max(upper(&valued));
        }
        Ok(())
    }

    // All plans share the same inventory support. Their advantage is
    // the minimum over cuts, so one certified upper bound suffices.
    // Bound the full difference, including uncertainty of the baseline.
    fn region_dominated(&self, side: Option<usize>, cuts: &[StageCut], reader: &super::publication::ReleasedReader<'_>) -> bool {
        self.baseline.len() == cuts.len() && self.baseline.iter().zip(cuts).any(|(baseline, cut)| {
            let Some((wealth, error)) = cut.zero_reward_support() else { return false };
            if error != 0.0 || baseline.span_error != 0.0 { return false; }
            let Some(continuation) = reader.score_upper(side, wealth) else { return false };
            Interval::point(continuation).sub(Interval::point(baseline.q))
                .and_then(|v| v.add(Interval::point(baseline.rounding)))
                .and_then(|v| v.add(Interval::point(baseline.truncation)))
                .is_ok_and(|bound| bound.upper <= self.incumbent)
        })
    }

    fn omit(&mut self, candidate: Candidate, reason: String, work: &mut dyn SolverWork) -> Result<()> {
        self.selection.omitted_count = self.selection.omitted_count.saturating_add(1);
        let unknown = reason.starts_with("Unknown");
        self.selection.model_unidentified |= unknown;
        // Streaming: the first omission of each kind is the evidence.
        if self.streaming && self.selection.omitted.iter().any(|(_, held)| held.starts_with("Unknown") == unknown) {
            return Ok(());
        }
        let extra = candidate_heap_bytes(&candidate) + reason.capacity();
        reserve_selection_entry(&mut self.selection.omitted, extra, work)?;
        self.selection.omitted.push((candidate, reason));
        Ok(())
    }

    /// One plan's values, one per inventory of the support, or the
    /// Unknown that withholds it. Every value is finite (the utility is
    /// finite on every path, `RewardMoments::utility`); the plan's B is the
    /// least over the cuts of its advantage over Keep at the same cut
    /// (`least`). Returns whether the plan was valued.
    #[cfg(test)]
    fn push(&mut self, candidate: Candidate, values: Vec<Result<PlanValue>>, work: &mut dyn SolverWork) -> Result<bool> {
        self.push_admitted(candidate, values, work, 0)
    }

    fn push_admitted(&mut self, candidate: Candidate, values: Vec<Result<PlanValue>>, work: &mut dyn SolverWork, scratch: u64) -> Result<bool> {
        let baseline = candidate.plan.commands.is_empty();
        let mut cuts: Vec<PlanValue> = Vec::with_capacity(values.len());
        let mut unknown = None;
        for value in values {
            match value {
                Ok(value) => cuts.push(value),
                Err(reason) if reason.starts_with("Unknown") => { unknown.get_or_insert(reason); }
                Err(reason) => return Err(reason),
            }
        }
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
            let weights = cuts.iter().map(|value| value.weights.len()).sum();
            super::inventory::reserve_solver_items::<(usize, f64)>(work, weights)?;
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
        } else if cuts.len() != self.baseline.len() {
            return Err("a plan is not valued at every inventory of the support".into());
        } else {
            cuts.iter().zip(&self.baseline)
                .map(|(plan, keep)| advantage(plan, keep))
                .collect::<Result<Vec<_>>>()
                .and_then(|bounds| least(&bounds))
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
        self.retain_valued(Valued { candidate, advantage, error }, work)?;
        self.selection.valued_count = self.selection.valued_count.saturating_add(1);
        self.incumbent = self.incumbent.max(score_interval(advantage, error)?.lower);
        Ok(true)
    }

    fn finish(mut self, search_ended: Option<String>, coverage: Coverage) -> Selection {
        self.selection.choice = choose(&self.selection.valued);
        // Retained in full: the runner-up from the plans not chosen.
        if !self.streaming {
            let chosen = self.selection.choice;
            self.selection.runner_up_upper = self.selection.valued.iter().enumerate().skip(1)
                .filter(|(index, _)| Some(*index) != chosen)
                .map(|(_, plan)| plan.upper())
                .fold(f64::NEG_INFINITY, f64::max);
        }
        self.selection.search_ended = search_ended;
        self.selection.coverage = coverage;
        self.selection
    }
}

/// Value every legal joint plan at the cut and select (module doc).
/// `previous`: the last committed decision's winner (`Decision::chosen`),
/// visited right after the baseline where still compatible
/// (`previous_plan`); the order only, never the domain.
/// `send_now`: the winner is sent at this cut (the live decision), so the
/// cut's request windows must be readable and bound the plans; a decision
/// on a release's own cut (its refinement comparison) sends nothing and
/// is not bounded by that instant's quota (`visit_staged`).
#[cfg(test)]
pub(crate) fn decide(
    cut: &ControlInputs<'_>,
    law: &DecisionLaw<'_>,
    table: &ReleasedTable,
    previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    send_now: bool,
    work: &mut dyn SolverWork,
) -> Result<Selection> {
    decide_over_support(std::slice::from_ref(cut), law, table, previous, legal, send_now, work)
}

/// `decide` at a cut whose inventory is known only within the support
/// the `cuts` enumerate (one cut per inventory, all else equal): each
/// plan is legal and valued at every one, against the baseline at the
/// same inventory, and keeps the least B (`least`). Every legal lots is
/// valued (module doc); a release's own-cut decision's selections are
/// compared plan by plan across condition partitions
/// (`action_difference_change`).
pub(crate) fn decide_over_support(
    cuts: &[ControlInputs<'_>],
    law: &DecisionLaw<'_>,
    table: &ReleasedTable,
    previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    send_now: bool,
    work: &mut dyn SolverWork,
) -> Result<Selection> {
    search(cuts, law, table, previous, legal, send_now, send_now, work)
}

// Exhaustive comparisons still check live quota when send_now is true.
// Only the production live scan uses anytime termination and retention.
#[allow(clippy::too_many_arguments)]
pub(super) fn search(
    cuts: &[ControlInputs<'_>],
    law: &DecisionLaw<'_>,
    table: &ReleasedTable,
    previous: Option<&Candidate>,
    legal: &dyn Fn(&Candidate, &mut dyn SolverWork) -> Result<()>,
    send_now: bool, anytime: bool,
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
    // The live decision streams (it sends one plan and records the
    // baseline, the choice and counts); a release's own-cut decision keeps
    // every plan for its plan-by-plan comparison.
    let mut selector = Selector::with_retention(anytime);
    // The live scan stops on its first positive. A comparison already
    // visiting multiple positives may break an exact tie, never delay it.
    let target = cut.volume_rate.filter(|_| !anytime).map(|r| reader.volume_target(r));
    let mut behind = false;
    let mut leader: Option<(usize, f64, Option<Interval>)> = None;
    let region_dominated = std::cell::Cell::new(false);
    let pending_dominated = std::cell::Cell::new([false; 2]);
    let stop = std::cell::Cell::new(None);
    let (ended, coverage) = visit_staged(&mut table.search_start.unwrap_or_default(), cuts, law, Some(table), previous, legal, send_now, work, &stop, &region_dominated, &pending_dominated, &mut |plan, _, stage_cuts, work| {
        match plan.omitted() {
            Ok((candidate, reason)) => {
                selector.omit(candidate, reason, work)?;
                Ok(false)
            }
            Err((candidate, staged)) => {
                let before = work.admitted();
                if !candidate.plan.commands.is_empty() {
                    let slots = staged.iter().try_fold(0usize, |sum, stage| sum.checked_add(stage.states.len()))
                        .ok_or("candidate payoff count overflow")?;
                    super::inventory::reserve_solver_items::<super::publication::Payoff>(work, slots)?;
                }
                let scratch = work.admitted().saturating_sub(before);
                let values = staged.iter()
                    .map(|staged| score_published(staged, &reader))
                    .collect::<Vec<_>>();
                let baseline = candidate.plan.commands.is_empty();
                selector.replaced = false;
                let valued = selector.push_admitted(candidate, values, work, scratch)?;
                if let Some(target) = target && valued {
                    let index = selector.selection.valued.len() - 1;
                    let bound = selector.selection.valued[index].bound();
                    if baseline || (behind && bound > 0. && leader.is_none_or(|(_,top,_)| bound >= top))
                    {
                        let cost = staged.iter().fold(0usize, |n, s| n.saturating_add(s.states.len()));
                        let volume = if cost >= work.remaining() { None } else {
                            work.charge(cost)?;
                            staged.iter().try_fold(None::<Interval>, |range, stage| {
                                let v = reader.maker(stage)?;
                                Some(Some(range.map_or(v, |r| r.hull(v))))
                            }).flatten()
                        };
                        if baseline {
                            behind = volume.is_some_and(|v| v.upper < target);
                        } else if leader.is_none_or(|(_,top,old)| bound > top
                            || (bound == top && volume.zip(old).is_some_and(|(a,b)| a.lower > b.upper)))
                        {
                            leader = Some((index, bound, volume));
                        }
                    }
                }
                if selector.streaming && (baseline || selector.replaced) {
                    let first = staged.into_iter().next().map(|stage| stage.states);
                    if baseline {
                        selector.selection.baseline_states = first;
                    } else {
                        selector.selection.best_states = first;
                    }
                }
                if anytime && valued && selector.replaced {
                    stop.set(Some(POSITIVE_END));
                } else if anytime && valued && baseline {
                    region_dominated.set(selector.region_dominated(None, stage_cuts, &reader));
                    pending_dominated.set([0, 1].map(|side| selector.region_dominated(Some(side), stage_cuts, &reader)));
                }
                Ok(valued)
            }
        }
    })?;
    let mut selection = selector.finish(ended, coverage);
    if let (Some(first), Some((winner, bound, _))) = (selection.choice, leader)
        && winner != first && selection.valued[first].bound() == bound
    {
        selection.choice = Some(winner);
        selection.runner_up_upper = selection.valued.iter().enumerate().skip(1)
            .filter(|(i,_)| *i != winner).map(|(_,v)| v.upper())
            .fold(f64::NEG_INFINITY, f64::max);
    }
    Ok(selection)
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
mod tests {
    use super::*;
    use crate::control::kernel::generator::tests::base;
    use crate::control::kernel::joint_fill;
    use std::collections::BTreeSet;

    #[test]
    fn recoupling_cannot_reach_unrelated_inventory_rows() {
        use super::super::publication::{CommonRead, Payoff};
        let (mut staged, mut read) = staged_read(0.002, 0, 0.0);
        staged.error = 0.5;
        staged.states[0].mass = 0.25;
        staged.states.resize(4, staged.states[0].clone());
        // Two fair binary factors. Both extremal couplings are feasible.
        read.common = Some(CommonRead { scope: std::sync::Arc::new(()),
            atoms: [0.003, 0.001, 0.001, 0.003].into_iter().enumerate().map(|(row, u)| Payoff {
                row, wealth: Interval::point(1.), cash: Interval::point(0.),
                second: Interval::point(1.), mass: Interval::point(0.25), utility: Interval::point(u),
            }).collect() });
        let full = score_read(&staged, Ok((read.clone(), 0.))).unwrap();
        assert!(full.q - full.truncation < 0.);
        staged.support_only = true;
        let local = score_read(&staged, Ok((read.clone(), 0.))).unwrap();
        assert!(local.q - local.truncation > 0.);
        assert!(local.q - local.truncation <= 0.001 && local.q + local.truncation >= 0.003);
        staged.states.pop();
        assert!(score_read(&staged, Ok((read, 0.))).is_err());
    }

    #[test]
    fn paired_shift_requires_same_reader_and_physical_row() {
        use std::sync::Arc;
        use super::super::{local::Cash, publication::CommonRead};
        let scope = Arc::new(());
        let plan = |scope, row, shift| {
            let x = Interval::point(shift);
            let w = Interval::point(1000.0);
            let c = Cash { mean: Interval::point(0.0), second: Interval::point(100.0) }.shifted(x).unwrap();
            let value = c.utility(w).unwrap();
            let common = CommonRead { scope, atoms: vec![super::super::publication::Payoff {
                row, wealth: w, cash: x, second: c.second, mass: Interval::point(1.0), utility: value,
            }] };
            PlanValue { q: value.midpoint(), rounding: value.width() / 2.0, common: Some(common),
                weights: Vec::new(), span_error: 0.0, truncation: 0.0 }
        };
        let keep = plan(scope.clone(), 1, 0.0);
        let (v, e) = advantage(&plan(scope.clone(), 1, 0.001), &keep).unwrap();
        assert!(v - e > 0.0);
        for other in [plan(scope, 2, 0.001), plan(Arc::new(()), 1, 0.001)] {
            let (v, e) = advantage(&other, &keep).unwrap();
            assert!(v - e < 0.0);
        }
    }

    #[test]
    fn transport_splits_rows_and_charges_unmatched_mass() {
        use super::super::{local::Cash, publication::Payoff};
        let atom = |row, mass, shift| {
            let wealth = Interval::point(1000.0);
            let cash = Interval::point(shift);
            let c = Cash { mean: Interval::point(0.0), second: Interval::point(100.0) }.shifted(cash).unwrap();
            Payoff { row, wealth, cash, mass: Interval::point(mass), second: c.second,
                utility: c.utility(wealth).unwrap() }
        };
        let left = [atom(1, 0.25, 0.001), atom(1, 0.25, 0.003), atom(2, 0.5, 0.002)];
        let mut right = [atom(1, 0.5, 0.0), atom(2, 0.5, 0.0)];
        let bound = coupled_difference(&left, &right).unwrap().unwrap();
        assert!(bound.lower > 0.0 && bound.lower <= 2e-6 && bound.upper >= 2e-6);
        right[1].wealth = Interval::new(999.999, 1000.001).unwrap();
        let uncertain = coupled_difference(&left, &right).unwrap().unwrap();
        assert!(uncertain.lower > 0.0 && uncertain.lower < bound.lower && uncertain.upper > bound.upper);
        right[1].wealth = Interval::point(1000.0);
        right[1].row = 3;
        let partial = coupled_difference(&left, &right).unwrap().unwrap();
        assert!(partial.lower < 0.0 && partial.upper > bound.upper);
    }

    fn joint(legs: Vec<JointLeg>) -> Candidate {
        let commands = legs.iter().enumerate().map(|(index, leg)| Command {
            id: index as u64 + 1,
            action: match *leg {
                JointLeg::Post { side, price_ticks, lots } => {
                    Action::Post { key: OrderKey { id: index as u64 + 1, generation: 0 }, side, price: price_ticks, lots }
                }
                JointLeg::Cancel { order_id } => Action::Cancel { key: OrderKey { id: order_id, generation: 1 } },
                JointLeg::Amend { order_id, price_ticks, total_lots } => Action::Amend {
                    key: OrderKey { id: order_id, generation: 1 }, new_generation: 2, price: price_ticks, total_lots,
                },
            },
        }).collect();
        Candidate { label_style: CandidateLabelStyle::Action, kind: CandidateKind::Joint { legs }, plan: Plan { commands }, risk_increasing: true }
    }

    fn baseline() -> Candidate {
        Candidate { label_style: CandidateLabelStyle::Wait, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false }
    }

    fn bid(price_ticks: i64) -> JointLeg {
        JointLeg::Post { side: 1, price_ticks, lots: 1 }
    }

    fn ask(price_ticks: i64) -> JointLeg {
        JointLeg::Post { side: -1, price_ticks, lots: 1 }
    }

    fn valued(candidate: Candidate, advantage: f64, error: f64) -> Valued {
        Valued { candidate, advantage, error }
    }

    /// A staged law and its value read on one row.
    #[test]
    fn scheduling_defers_only_nonpositive_support_and_keeps_proposals_aligned() {
        let hints = [
            (Some((-0.8, -0.2)), 1), (Some((-0.3, 0.4)), 20),
            (Some((0.1, 0.6)), 10), (Some((-0.5, -0.1)), 1), (None, 1),
        ].map(|(interval, read_ns)| Refinement { interval, read_ns, volume: 0. });
        let mut exposure = Exposure::default();
        for i in 0..hints.len() {
            exposure.proposals.push(vec![RelativeCommand::Post { side: 0, improve_ticks: i as i64, lots: 1 }]);
            let mut stage = staged_read(0., i, 0.).0;
            stage.states[0].cash = Interval::point(i as f64);
            exposure.candidates.push(vec![stage]);
        }
        let original = exposure.clone();
        let mut changed = exposure.clone();
        changed.schedule(&hints, false);
        assert_eq!(changed.candidates.len(), hints.len());
        assert!(changed.ended.is_none());
        assert_eq!(exposure.schedule(&hints, true), (false, None));
        assert!(exposure.ended.is_some());
        assert_eq!(exposure.candidates.len(), 3);
        for (index, original) in [2, 1, 4].into_iter().enumerate() {
            assert_eq!(exposure.candidates[index][0].states[0].cash, Interval::point(original as f64));
            assert_eq!(exposure.proposals[index], [RelativeCommand::Post { side: 0, improve_ticks: original, lots: 1 }]);
        }
        let cheaper = Refinement { interval: Some((-0.1, 0.2)), read_ns: 2, volume: 0. };
        assert!(cheaper.priority(0.) > hints[1].priority(0.));
        assert_eq!(cheaper.priority(0.2), 0.);
        let mut alternate = original;
        let mut open = hints;
        open[2] = cheaper;
        assert_eq!(alternate.schedule(&open, true), (true, None));
        assert_eq!(alternate.candidates[0][0].states[0].cash, Interval::point(2.));
        let negative = [hints[0]; 5];
        assert_eq!(changed.schedule(&negative, true), (false, None));
        assert_eq!(changed.candidates.len(), 1);
        assert!(changed.ended.is_some());
    }

    fn staged_read(value: f64, row: usize, span_error: f64) -> (Staged, ValueRead) {
        let staged = Staged {
            support_only: false,
            states: vec![crate::control::pipeline::Branch { state: base(), cash: Interval::point(0.0), wealth: Some(Interval::point(1.0)), mass: 1.0 }],
            error: 0.0,
        };
        (staged, ValueRead { common: None, value, weights: vec![(row, 1.0)], span_error, span: 0.01 })
    }

    fn select(plans: Vec<(Candidate, Result<(f64, f64)>)>) -> Result<Selection> {
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        for (row, (candidate, read)) in plans.into_iter().enumerate() {
            let value = read.and_then(|(value, span_error)| {
                let (staged, read) = staged_read(value, row, span_error);
                score(&staged, read).map(|value| vec![value])
            });
            let value = match value {
                Ok(values) => values.into_iter().map(Ok).collect(),
                Err(reason) => vec![Err(reason)],
            };
            selector.push(candidate, value, &mut work)?;
        }
        Ok(selector.finish(None, Coverage::default()))
    }

    /// §8 numerical counterexample: A = .0030 with ε = .0040 and A = .0020
    /// with ε = .0001: B is computed for both first, and the resolved
    /// positive B wins; the unresolved larger A does not block it.
    #[test]
    fn largest_positive_b_not_largest_a() {
        let plans = [
            valued(baseline(), 0.0, 0.0),
            valued(joint(vec![bid(99)]), 0.0030, 0.0040),
            valued(joint(vec![ask(101)]), 0.0020, 0.0001),
        ];
        assert_eq!(choose(&plans), Some(2));
        // Without a positive B the baseline stands.
        assert_eq!(choose(&plans[..2]), None);
    }

    /// Equal B: the first plan in the enumeration's stable legal order.
    #[test]
    fn ties_keep_the_stable_order() {
        let plans = [
            valued(baseline(), 0.0, 0.0),
            valued(joint(vec![bid(99)]), 0.0020, 0.0001),
            valued(joint(vec![ask(101)]), 0.0020, 0.0001),
            valued(joint(vec![bid(98)]), -0.0010, 0.0001),
        ];
        assert_eq!(choose(&plans), Some(1));
        let nan = [valued(baseline(), 0.0, 0.0), valued(joint(vec![bid(99)]), f64::NAN, 0.0)];
        assert_eq!(choose(&nan), None);
        // The rule alone, with no candidates: the reference reactions'.
        assert_eq!(choose_by_advantage([(0.0030, 0.0040), (0.0020, 0.0001)]), Some(1));
        assert_eq!(choose_by_advantage([(0.0020, 0.0001), (0.0020, 0.0001)]), Some(0));
        assert_eq!(choose_by_advantage([(0.0001, 0.0001), (f64::NAN, 0.0), (-0.001, 0.0)]), None);
        assert_eq!(choose_by_advantage(std::iter::empty()), None);
    }

    /// §8 positive opportunity (X = 100, bid 99.99 / ask 100.01): with
    /// Q − Q(Wait) = .00190, .00105, .00395 for Bid, Ask, Both and
    /// ε = .00005: the production score chooses both sides. Request
    /// counts remain diagnostics.
    #[test]
    fn positive_opportunity_posts_both_sides() {
        let selection = select(vec![
            (baseline(), Ok((0.0, 0.00005))),
            (joint(vec![bid(9999)]), Ok((0.00190, 0.00005))),
            (joint(vec![ask(10001)]), Ok((0.00105, 0.00005))),
            (joint(vec![bid(9999), ask(10001)]), Ok((0.00395, 0.00005))),
        ]).unwrap();
        let advantages: Vec<f64> = selection.valued.iter().map(|plan| plan.advantage).collect();
        for (got, want) in advantages.iter().zip([0.0, 0.00190, 0.00105, 0.00395]) {
            assert!((got - want).abs() < 1e-12, "{got} vs {want}");
        }
        // ‖w_a − w_0‖₁ = 2 on distinct rows: ε = E_V plus the roundoff.
        let error = selection.valued[3].error;
        assert!(error >= 0.00005 && error < 0.00005 + 1e-12);
        assert_eq!(selection.choice, Some(3));
    }

    /// A negative opportunity waits: no plan has a positive B.
    #[test]
    fn negative_opportunity_waits() {
        let selection = select(vec![
            (baseline(), Ok((0.0, 0.00005))),
            (joint(vec![bid(9999)]), Ok((-0.0004, 0.00005))),
            (joint(vec![ask(10001)]), Ok((0.00001, 0.00005))),
            (joint(vec![bid(9999), ask(10001)]), Ok((0.00001, 0.00005))),
        ]).unwrap();
        // Every nonnegative point advantage is below its numerical error.
        assert!(selection.valued.iter().skip(1).all(|plan| plan.bound() <= 0.0));
        assert_eq!(selection.choice, None);
    }

    /// §8 Keep versus re-queueing at the same spread: the requeued order's
    /// continuation is .0011 lower (T = .40, C = −.0008 against .55,
    /// −.0012): Keep is .0011 better and stays.
    #[test]
    fn good_queue_keeps() {
        let keep = Candidate { label_style: CandidateLabelStyle::Keep, ..baseline() };
        let selection = select(vec![
            (keep, Ok((0.0030, 0.00001))),
            (joint(vec![JointLeg::Amend { order_id: 7, price_ticks: 9999, total_lots: 1 }]), Ok((0.0019, 0.00001))),
        ]).unwrap();
        assert!((selection.valued[1].advantage + 0.0011).abs() < 1e-12);
        assert_eq!(selection.choice, None);
    }

    /// An Unknown plan omits only itself: the positive winner stands. The
    /// baseline's Unknown is the decision's and is never replaced by a value.
    #[test]
    fn unrelated_unknown_does_not_block_a_positive_winner() {
        let selection = select(vec![
            (baseline(), Ok((0.0, 0.00001))),
            (joint(vec![bid(9998)]), Err("Unknown: a deeper level has no queue law".into())),
            (joint(vec![ask(10001)]), Ok((0.0010, 0.00001))),
        ]).unwrap();
        assert_eq!(selection.omitted.len(), 1);
        assert_eq!(selection.valued.len(), 2);
        assert_eq!(selection.choice, Some(1));
        let missing = select(vec![
            (baseline(), Err("Unknown: no released row for the baseline".into())),
            (joint(vec![ask(10001)]), Ok((0.0010, 0.00001))),
        ]);
        assert!(missing.is_err());
    }

    /// Unbooked fills: a plan is valued at every inventory of the support
    /// against the baseline there and keeps the least B; its upper end is
    /// the least A + ε. One inventory keeps its own (A, ε).
    #[test]
    fn unbooked_support_takes_the_least_b() {
        let (advantage, error) = least(&[(0.0030, 0.0010), (0.0010, 0.0005)]).unwrap();
        assert!(advantage - error <= 0.0005 && advantage - error > 0.0005 - 1e-15);
        assert!(advantage + error >= 0.0015 && advantage + error < 0.0015 + 1e-15);
        assert_eq!(least(&[(0.0030, 0.0010)]).unwrap(), (0.0030, 0.0010));
        assert!(least(&[]).is_err());
        // Through the selector: the plan valued at both inventories against
        // the baseline at each.
        let at = |value: f64, row: usize| {
            let (staged, read) = staged_read(value, row, 0.00001);
            score(&staged, read).unwrap()
        };
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        selector.push(baseline(), vec![Ok(at(0.0, 0)), Ok(at(0.0010, 1))], &mut work).unwrap();
        selector.push(joint(vec![bid(9999)]), vec![Ok(at(0.0031, 2)), Ok(at(0.0021, 3))], &mut work).unwrap();
        assert!(selector.push(joint(vec![ask(10001)]), vec![Ok(at(0.0031, 2))], &mut work).is_err());
        let selection = selector.finish(None, Coverage::default());
        // A = .0031 at the first inventory and .0011 at the second.
        assert!((selection.valued[1].bound() - (0.0011 - 0.00001)).abs() < 1e-12);
        assert_eq!(selection.choice, Some(1));
    }

    /// Every cut of the support is valued (the utility is finite on every
    /// path): B is the least advantage over the cuts; a plan Unknown at any
    /// cut is omitted, and an Unknown Keep is the decision's Unknown.
    #[test]
    fn every_cut_is_finite_and_an_unknown_cut_withholds_the_plan() {
        let at = |value: f64, row: usize| {
            let (staged, read) = staged_read(value, row, 0.00001);
            score(&staged, read).unwrap()
        };
        let unknown = || Err("Unknown: test".to_string());
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        assert!(selector.push(baseline(), vec![Ok(at(-0.4, 0)), Ok(at(0.0010, 1))], &mut work).unwrap());
        assert!(selector.push(joint(vec![bid(9999)]), vec![Ok(at(0.5, 2)), Ok(at(0.0021, 3))], &mut work).unwrap());
        assert!(!selector.push(joint(vec![ask(10001)]), vec![Ok(at(0.5, 2)), unknown()], &mut work).unwrap());
        let selection = selector.finish(None, Coverage::default());
        assert_eq!(selection.valued.len(), 2);
        // B from the binding inventory: .0021 − .0010.
        assert!((selection.valued[1].advantage - 0.0011).abs() < 1e-12);
        assert_eq!(selection.choice, Some(1));
        assert!(selection.omitted.iter().any(|(_, reason)| reason.starts_with("Unknown")));
        let mut refused = Selector::new();
        assert!(refused.push(baseline(), vec![unknown()], &mut work).unwrap_err().starts_with("Unknown"));
    }

    /// A test size rule: the venue minimum grows to 2 lots at prices ≥ 102
    /// and the mandate admits 3 Post lots per side.
    struct Sizes;
    impl SizeRule for Sizes {
        fn sizes(&self, _: usize, price_ticks: i64, amend: bool) -> Result<(u64, u64)> {
            let least = if price_ticks >= 102 { 2 } else { 1 };
            Ok((least, if amend { u64::MAX } else { 3 }))
        }
    }

    type Leg = (usize, &'static str, i64, u64);

    fn leg(observed: &Observable, change: &Change) -> Leg {
        let Change::Send { side, command } = change else { panic!("not a send") };
        let order = command.replacement.map_or((0, 0), |order| (order.price_ticks, order.lots));
        let kind = match command.kind {
            joint_fill::CommandKind::Post => "post",
            joint_fill::CommandKind::Cancel => "cancel",
            joint_fill::CommandKind::Amend { .. } => "amend",
            joint_fill::CommandKind::Reduce => "reduce",
        };
        assert!(kind != "cancel" || observed.orders[*side].is_some());
        (*side, kind, order.0, order.1)
    }

    /// The independent exhaustive domain: every price on the grid and
    /// every size, filtered by the definition (passive at or inside the
    /// best, sizes of the venue/mandate rule within the inventory room,
    /// Cancel or Amend of a working order, Post on an empty side, pairs
    /// that do not cross).
    fn exhaustive(observed: &Observable, maximum: i64) -> BTreeSet<Vec<Leg>> {
        let [best_bid, best_ask] = observed.economic_bbo_atoms.unwrap();
        let side_plans = |side: usize| -> Vec<Leg> {
            let mut out = Vec::new();
            let working = observed.orders[side].is_some();
            if working {
                out.push((side, "cancel", 0, 0));
            }
            let room = if side == 0 { maximum - observed.inventory } else { maximum + observed.inventory };
            for price in 1..=200i64 {
                let passive = if side == 0 { (best_bid..best_ask).contains(&price) } else { price > best_bid && price <= best_ask };
                if !passive {
                    continue;
                }
                let (least, most) = Sizes.sizes(side, price, working).unwrap();
                for lots in 1..=50u64 {
                    if lots >= least && lots <= most && lots as i64 <= room {
                        out.push((side, if working { "amend" } else { "post" }, price, lots));
                    }
                }
            }
            out
        };
        let (bids, asks) = (side_plans(0), side_plans(1));
        let mut plans = BTreeSet::new();
        plans.insert(Vec::new());
        for plan in bids.iter().chain(&asks) {
            plans.insert(vec![*plan]);
        }
        for b in &bids {
            for a in &asks {
                if b.1 == "cancel" || a.1 == "cancel" || b.2 < a.2 {
                    plans.insert(vec![*b, *a]);
                }
            }
        }
        plans
    }

    fn enumerated(observed: &Observable, domain: &Domain<'_>) -> (Vec<Vec<Leg>>, u128) {
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(observed, domain, 1, &Sizes, &mut work).unwrap();
        let mut plans = Vec::new();
        candidates.for_each(&mut work, &mut |plan, _| {
            let changes = materialize(observed, plan, 1)?;
            plans.push(changes.iter().map(|change| leg(observed, change)).collect());
            Ok(())
        }).unwrap();
        (plans, candidates.count())
    }

    /// §8: the direct enumeration equals an independent exhaustive one,
    /// visits each plan once with the baseline first, and its count is
    /// the domain's.
    #[test]
    fn direct_enumeration_matches_exhaustive() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        state.core.inventory = 1;
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None };
        for working_bid in [false, true] {
            if working_bid {
                state.core.orders[0] = Some(joint_fill::Order {
                    key: OrderKey { id: 9, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 1,
                });
            }
            let observed = Observable::of(&state);
            let (plans, count) = enumerated(&observed, &domain);
            assert_eq!(plans.first(), Some(&Vec::new()));
            let unique: BTreeSet<_> = plans.iter().cloned().collect();
            assert_eq!(unique.len(), plans.len(), "a plan is visited twice");
            assert_eq!(unique, exhaustive(&observed, 3));
            assert_eq!(count, plans.len() as u128);
        }
    }

    /// §6.1 "incumbent/known opportunity first": a known pair is visited
    /// right after the baseline and not again; the domain is unchanged. A
    /// known plan outside the domain changes nothing.
    #[test]
    fn known_opportunity_first() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let observed = Observable::of(&state);
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None };
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
        let visit = |known: &[RelativeCommand]| {
            let mut plans: Vec<Vec<RelativeCommand>> = Vec::new();
            let mut budget = usize::MAX;
            candidates.for_each_from(&[known], &mut budget, &mut |plan, _| {
                plans.push(plan.to_vec());
                Ok(())
            }).unwrap();
            plans
        };
        let plain = visit(&[]);
        let known = [
            RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 1 },
            RelativeCommand::Post { side: 1, improve_ticks: 1, lots: 3 },
        ];
        let first = visit(&known);
        assert_eq!(first[1], known.to_vec());
        assert_eq!(first.len(), plain.len());
        assert_eq!(first.iter().cloned().collect::<BTreeSet<_>>(), plain.iter().cloned().collect::<BTreeSet<_>>());
        // Outside the domain (4 lots exceed the mandate's 3): the plain order.
        let outside = [RelativeCommand::Post { side: 1, improve_ticks: 0, lots: 4 }];
        assert_eq!(visit(&outside), plain);
        // Crossing prices (bid 103, ask 101) are not a plan.
        let crossing = [
            RelativeCommand::Post { side: 0, improve_ticks: 3, lots: 1 },
            RelativeCommand::Post { side: 1, improve_ticks: 3, lots: 1 },
        ];
        assert_eq!(visit(&crossing), plain);
    }

    /// final design "联合报价搜索" "仍相容上一赢家与参考计划优先": the previous winner, still in
    /// the domain, is visited right after the baseline and before the
    /// reference plan, each once; the domain is unchanged. The Core winner
    /// maps back to its relative plan at this observation; an Amend in
    /// effect keeps, and a leg on an order no longer working drops it.
    #[test]
    fn previous_winner_first() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let observed = Observable::of(&state);
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None };
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
        let visit = |prior: &[&[RelativeCommand]]| {
            let mut plans: Vec<Vec<RelativeCommand>> = Vec::new();
            let mut budget = usize::MAX;
            candidates.for_each_from(prior, &mut budget, &mut |plan, _| {
                plans.push(plan.to_vec());
                Ok(())
            }).unwrap();
            plans
        };
        let plain = visit(&[]);
        // The winner of the last decision: a bid Post at 102 for 2 lots.
        let winner = joint(vec![JointLeg::Post { side: 1, price_ticks: 102, lots: 2 }]);
        let previous = previous_plan(&observed, [0, 0], &winner, 1).unwrap();
        assert_eq!(previous, vec![RelativeCommand::Post { side: 0, improve_ticks: 2, lots: 2 }]);
        let reference = [
            RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 1 },
            RelativeCommand::Post { side: 1, improve_ticks: 1, lots: 3 },
        ];
        let ordered = visit(&[&previous, &reference]);
        assert!(ordered[0].is_empty());
        assert_eq!(ordered[1], previous);
        assert_eq!(ordered[2], reference.to_vec());
        assert_eq!(ordered.len(), plain.len());
        assert_eq!(ordered.iter().cloned().collect::<BTreeSet<_>>(), plain.iter().cloned().collect::<BTreeSet<_>>());
        // A winner the domain no longer holds (1 lot under the 2-lot venue
        // minimum at 102) leaves the reference plan first.
        let stale = [RelativeCommand::Post { side: 0, improve_ticks: 2, lots: 1 }];
        assert_eq!(visit(&[&stale, &reference])[1], reference.to_vec());
        // With a working bid (order 9 at 101, 1 lot left): an Amend already
        // in effect keeps; one to another price maps to the relative Amend;
        // a Cancel of an order not working here maps to nothing.
        state.core.orders[0] = Some(joint_fill::Order {
            key: OrderKey { id: 9, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 1,
        });
        let working = Observable::of(&state);
        let in_effect = joint(vec![JointLeg::Amend { order_id: 9, price_ticks: 101, total_lots: 1 }]);
        assert_eq!(previous_plan(&working, [0, 0], &in_effect, 1), None);
        let moved = joint(vec![JointLeg::Amend { order_id: 9, price_ticks: 102, total_lots: 3 }]);
        assert_eq!(previous_plan(&working, [1, 0], &moved, 1),
            Some(vec![RelativeCommand::Amend { side: 0, improve_ticks: 2, lots: 2 }]));
        let gone = joint(vec![JointLeg::Cancel { order_id: 7 }]);
        assert_eq!(previous_plan(&working, [0, 0], &gone, 1), None);
    }

    /// The priority search, with a previous winner and a reference plan
    /// first, visits exactly the independent brute-force domain
    /// (`exhaustive`: Keep/Wait, every one-sided command of each side, and
    /// every pair of one bid and one ask command whose prices do not
    /// cross), item by item, each plan once, its count the domain's; with
    /// and without a working order, at several inventories.
    #[test]
    fn priority_search_matches_brute_force() {
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None };
        for inventory in [-2i64, 0, 1] {
            for working_bid in [false, true] {
                let mut state = base();
                state.core.economic_bbo_atoms = Some([100, 104]);
                state.core.inventory = inventory;
                if working_bid {
                    state.core.orders[0] = Some(joint_fill::Order {
                        key: OrderKey { id: 9, generation: 1 }, price_ticks: 101, ahead: 0, remaining: 1,
                    });
                }
                let observed = Observable::of(&state);
                let mut work = usize::MAX;
                let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
                let (previous, reference) = if working_bid {
                    (vec![RelativeCommand::Amend { side: 0, improve_ticks: 2, lots: 2 }],
                     vec![RelativeCommand::Cancel { side: 0 }, RelativeCommand::Post { side: 1, improve_ticks: 0, lots: 2 }])
                } else {
                    (vec![RelativeCommand::Post { side: 0, improve_ticks: 1, lots: 1 }],
                     vec![RelativeCommand::Post { side: 0, improve_ticks: 0, lots: 1 }, RelativeCommand::Post { side: 1, improve_ticks: 1, lots: 2 }])
                };
                let mut plans: Vec<Vec<Leg>> = Vec::new();
                let mut budget = usize::MAX;
                candidates.for_each_from(&[&previous, &reference], &mut budget, &mut |plan, _| {
                    let changes = materialize(&observed, plan, 1)?;
                    plans.push(changes.iter().map(|change| leg(&observed, change)).collect());
                    Ok(())
                }).unwrap();
                assert_eq!(plans.first(), Some(&Vec::new()));
                let expected = exhaustive(&observed, 3);
                let visited: BTreeSet<_> = plans.iter().cloned().collect();
                assert_eq!(visited.len(), plans.len(), "a plan is visited twice");
                for plan in &expected {
                    assert!(visited.contains(plan), "not visited: {plan:?}");
                }
                for plan in &visited {
                    assert!(expected.contains(plan), "outside the domain: {plan:?}");
                }
                assert_eq!(candidates.count(), plans.len() as u128);
            }
        }
    }

    /// final design "联合报价搜索" "避免先遍历全单侧数量才开始双侧": a budget for a few plans
    /// reaches one-sided plans of both sides and two-sided plans, the
    /// first shell being the best's least sizes on each side and their
    /// pair; the plans reached before the budget ends are kept.
    #[test]
    fn budget_truncation_reaches_one_and_two_sided_plans() {
        let mut state = base();
        state.core.economic_bbo_atoms = Some([100, 104]);
        let observed = Observable::of(&state);
        let domain = Domain { quote_sides: [true, true], maximum_inventory_lots: 3, depth: None };
        let mut work = usize::MAX;
        let candidates = CandidateDomain::of(&observed, &domain, 1, &Sizes, &mut work).unwrap();
        let mut budget = 8usize;
        let mut plans: Vec<Vec<RelativeCommand>> = Vec::new();
        let ended = candidates.for_each(&mut budget, &mut |plan, _| {
            plans.push(plan.to_vec());
            Ok(())
        });
        assert!(ended.is_err(), "the budget ends the search");
        assert_eq!(plans.len(), 8);
        let post = |side, improve_ticks, lots| RelativeCommand::Post { side, improve_ticks, lots };
        assert_eq!(plans[1], vec![post(0, 0, 1)]);
        assert_eq!(plans[2], vec![post(1, 0, 2)]);
        assert_eq!(plans[3], vec![post(0, 0, 1), post(1, 0, 2)]);
        let one_sided = |side: usize| plans.iter().filter(|plan| plan.len() == 1 && plan[0].side() == side).count();
        let two_sided = plans.iter().filter(|plan| plan.len() == 2).count();
        assert!(one_sided(0) >= 2 && one_sided(1) >= 2);
        assert!(two_sided >= 3, "two-sided plans are reached before every one-sided size");
        // The one-sided plans of the domain outnumber the budget: the old
        // order (all one-sided first) would have reached no pair.
        assert!(candidates.sides[0].count() + candidates.sides[1].count() > 7);
    }
}
