//! The live decision on the one published value (final design §2, §6.1;
//! #407 A3): every legal joint plan at the cut — Keep, and per side Post,
//! Cancel or Amend at every passive price with a law (inside the spread, at
//! the best, behind it within the covered depth) with every legal size
//! (`reference::CandidateDomain`, streamed direct enumeration) — is staged
//! (`pipeline::StageCut::stage`: the post-submission state law S_a and the
//! reward j_a of its requests) and valued on the release table:
//!
//!   Q(a) = j_a + Σ_j w_a(j) V_j(now),   A(a) = Q(a) − Q(a0),
//!   ε(a) = ‖w_a − w_0‖₁ E_V / 2 + (e_a·span_a + e_0·span_0) + r_a + r_0 + 4u(|Q(a)| + |Q(a0)|),
//!   B(a) = A(a) − ε(a),
//!
//! E_V the span error of the values read (tails, interpolation), e the
//! staged phase posteriors' truncation mass, r the half width of the
//! immediate reward's enclosure, u the unit roundoff. Among every valued
//! plan the one of largest positive B is chosen, ties to the first in the
//! enumeration's stable legal order; with none, a0 (Keep/Wait). ε is
//! numerical only: the reward enclosures of the model are not an
//! approximation of it (`publication::ReleasedPiece::enclosure`).
//!
//! `score`, `advantage` and `choose` are pure: the reference policy of the
//! release (A2) scores its proposals with the same functions.

use super::interval::Interval;
use super::inventory::SolverWork;
use super::kernel::generator::{ModelState, Observable};
use super::kernel::joint_fill::{Change, CommandKind};
use super::pipeline::{CommandPhases, StageCut, Staged, core_cut_state};
use super::publication::{ReleasedTable, ValueRead};
use super::reference::{CandidateDomain, Domain, RelativeCommand, SizeRule, materialize};
use super::reward::OperatingConstraints;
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
    pub constraints: &'a OperatingConstraints,
}

/// score(plan, cut, release) (§1): Q(a) = j_a + Σ w_a V and what bounds
/// its numerical error.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PlanValue {
    pub q: f64,
    /// The projection weights of S_a on the table's rows.
    pub weights: Vec<(usize, f64)>,
    /// Span error of the values read (E_V).
    pub span_error: f64,
    /// The staged law's unresolved mass times the span of the values read.
    pub truncation: f64,
    /// Half width of the immediate reward's enclosure.
    pub rounding: f64,
}

/// Q(a) of a staged plan read on the release (pure).
pub(crate) fn score(constraints: &OperatingConstraints, staged: &Staged, read: ValueRead) -> Result<PlanValue> {
    let immediate = constraints.score(&staged.immediate)?;
    let q = immediate.midpoint() + read.value;
    let truncation = staged.error * read.span;
    if !(q.is_finite() && truncation.is_finite() && truncation >= 0.0) {
        return Err("plan value is not finite".into());
    }
    Ok(PlanValue { q, weights: read.weights, span_error: read.span_error, truncation, rounding: immediate.width() / 2.0 })
}

/// A(a) = Q(a) − Q(a0) and ε_num(a, a0) (§2, §5.1: ‖w_a − w_0‖₁ E_V / 2
/// plus every other arithmetic bound of both reads), pure.
pub(crate) fn advantage(plan: &PlanValue, baseline: &PlanValue) -> Result<(f64, f64)> {
    let span_error = plan.span_error.max(baseline.span_error);
    let other = plan.truncation + baseline.truncation + plan.rounding + baseline.rounding
        + 4.0 * EPS * (plan.q.abs() + baseline.q.abs());
    let error = action_difference_error(&plan.weights, &baseline.weights, span_error, other)?;
    Ok((plan.q - baseline.q, error))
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
        self.advantage - self.error
    }
}

/// a* (§2): among the valued plans after the baseline (index 0), the
/// first, in the enumeration's stable legal order, of the largest
/// positive B; None: the baseline. Every plan's B is computed before the
/// largest is taken: a plan whose error leaves its B nonpositive never
/// blocks another plan's positive B.
pub(crate) fn choose(valued: &[Valued]) -> Option<usize> {
    let mut best: Option<(usize, f64)> = None;
    for (index, plan) in valued.iter().enumerate().skip(1) {
        let bound = plan.bound();
        if bound > 0.0 && best.is_none_or(|(_, top)| bound > top) {
            best = Some((index, bound));
        }
    }
    best.map(|(index, _)| index)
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
}

/// Coverage of the direct enumeration (§6.1 "evaluated/eligible/uncovered
/// counts"). Plan counts saturate at u64::MAX.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    /// Plans of the covered legal domain: Keep, one-sided, non-crossing pairs.
    pub plans: u64,
    /// Plans the enumeration reached (valued or omitted with a reason).
    pub visited: u64,
    pub valued: u64,
    /// Two-sided plans of the domain, and of them valued.
    pub pairs: u64,
    pub pairs_valued: u64,
    /// Ask (0) and bid (1), as the operating report counts them.
    pub sides: [SideCoverage; 2],
    /// Ticks behind each best through which the cut's depth has a law:
    /// legal prices deeper are outside the covered domain.
    pub covered_depth_ticks: [u64; 2],
}

impl Coverage {
    /// The coverage of a plan valued at every inventory of a support:
    /// the domain's largest, the valued counts' least.
    fn least(self, other: Self) -> Self {
        let side = |a: SideCoverage, b: SideCoverage| SideCoverage {
            prices: a.prices.max(b.prices),
            no_legal_quantity: a.no_legal_quantity.max(b.no_legal_quantity),
            valued: a.valued.min(b.valued),
            uncovered: a.uncovered.max(b.uncovered),
        };
        Self {
            plans: self.plans.max(other.plans),
            visited: self.visited.min(other.visited),
            valued: self.valued.min(other.valued),
            pairs: self.pairs.max(other.pairs),
            pairs_valued: self.pairs_valued.min(other.pairs_valued),
            sides: [side(self.sides[0], other.sides[0]), side(self.sides[1], other.sides[1])],
            covered_depth_ticks: [0, 1].map(|s| self.covered_depth_ticks[s].min(other.covered_depth_ticks[s])),
        }
    }
}

/// Candidates not valued, with the reason.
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
}

/// Heap bytes a retained candidate owns beyond its own size.
fn candidate_heap_bytes(candidate: &Candidate) -> usize {
    let legs = match &candidate.kind {
        CandidateKind::Joint { legs } => legs.capacity() * std::mem::size_of::<JointLeg>(),
        _ => 0,
    };
    legs + candidate.plan.commands.capacity() * std::mem::size_of::<Command>()
        + candidate.plan.commands.iter().map(|command| command.after_ack.capacity() * std::mem::size_of::<u64>()).sum::<usize>()
}

/// Admit the next growth of a retained search result and the heap it
/// owns (`extra` bytes) before retaining it.
fn reserve_selection_entry<T>(entries: &mut Vec<T>, extra: usize, work: &mut dyn SolverWork) -> Result<()> {
    if entries.len() == entries.capacity() {
        let capacity = entries.capacity().checked_mul(2).unwrap_or(usize::MAX).max(4);
        let additional = capacity.checked_sub(entries.len()).ok_or("selection capacity overflow")?;
        super::inventory::reserve_solver_items::<T>(work, capacity)?;
        entries.try_reserve_exact(additional).map_err(|_| "solver resource exhausted: retained search results")?;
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
        commands.push(Command { id: command_id, after_ack: Vec::new(), action });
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
/// filled) and the mandate's Post capacity per side.
struct CutSizes<'a, 'b> {
    cut: &'a ControlInputs<'b>,
    /// Lots the working order of each side has filled.
    filled: [u64; 2],
}

impl SizeRule for CutSizes<'_, '_> {
    fn sizes(&self, side: usize, price_ticks: i64, amend: bool) -> Result<(u64, u64)> {
        let price_atoms = price_ticks.checked_mul(self.cut.tick_atoms).ok_or("candidate price overflow")?;
        let least = u64::try_from(self.cut.contract.minimum_post_lots(price_atoms)?)
            .map_err(|_| "negative venue minimum lots")?;
        if amend {
            return Ok((least.saturating_sub(self.filled[side]).max(1), u64::MAX));
        }
        let capacity = if side == 0 { self.cut.bid_lots } else { self.cut.ask_lots };
        let capacity = capacity.map_or(0, |lots| u64::try_from(lots.max(0)).unwrap_or(0));
        Ok((least, capacity))
    }
}

/// Whether the cut's request windows admit a plan's commands: their
/// remaining admissions per operation (§6.1 request quota;
/// `ControlInputs::admitted`) and the Amend and Cancel permissions. Sizes
/// and capacities are the enumeration's (`CutSizes`); the engine's quote
/// gate checks the rest through `legal`.
fn mandate_admits(cut: &ControlInputs<'_>, plan: &Plan) -> bool {
    use super::model::CommandOperation;
    let count = |operation: CommandOperation| plan.commands.iter().filter(|command| match (&command.action, operation) {
        (Action::Post { .. }, CommandOperation::Post) => true,
        (Action::Cancel { .. }, CommandOperation::Cancel) => true,
        (Action::Amend { .. }, CommandOperation::Amend) => true,
        _ => false,
    }).count() as u64;
    let windows = [CommandOperation::Post, CommandOperation::Cancel, CommandOperation::Amend].into_iter()
        .all(|operation| cut.admitted(operation).is_none_or(|admitted| count(operation) <= admitted));
    windows && plan.commands.iter().all(|command| match &command.action {
        Action::Post { .. } => true,
        Action::Amend { .. } => cut.amend_allowed,
        Action::Cancel { .. } => cut.cancel_allowed,
        Action::Reduce { .. } => false,
    })
}

/// One plan of the cut's enumeration: staged, or omitted with the reason.
enum StagedPlan {
    Staged(Candidate, Staged),
    Omitted(Candidate, String),
}

/// Per side, per level of the domain: legal sizes, one-sided plans
/// reached, one-sided plans valued.
struct LevelTally {
    counts: [Vec<(u64, u64, u64)>; 2],
}

impl LevelTally {
    fn new(domain: &CandidateDomain, work: &mut dyn SolverWork) -> Result<Self> {
        let mut counts: [Vec<(u64, u64, u64)>; 2] = Default::default();
        for (side, levels) in counts.iter_mut().enumerate() {
            let source = &domain.sides[side].levels;
            super::inventory::reserve_solver_items::<(u64, u64, u64)>(work, source.len())?;
            levels.try_reserve_exact(source.len()).map_err(|_| "solver resource exhausted: coverage")?;
            levels.extend(source.iter().map(|level| (level.sizes(), 0, 0)));
        }
        Ok(Self { counts })
    }

    fn level(&mut self, domain: &CandidateDomain, plan: &[RelativeCommand]) -> Option<&mut (u64, u64, u64)> {
        let [command] = plan else { return None };
        let (side, improve) = match *command {
            RelativeCommand::Post { side, improve_ticks, .. } | RelativeCommand::Amend { side, improve_ticks, .. } => (side, improve_ticks),
            RelativeCommand::Cancel { .. } => return None,
        };
        let index = domain.sides[side].levels.iter().position(|level| level.improve_ticks == improve)?;
        self.counts[side].get_mut(index)
    }

    fn coverage(&self, coverage: &mut Coverage) {
        for (side, levels) in self.counts.iter().enumerate() {
            // The report counts the ask as 0, the bid as 1.
            let out = &mut coverage.sides[1 - side];
            for &(sizes, reached, valued) in levels {
                out.prices += 1;
                if sizes == 0 {
                    out.no_legal_quantity += 1;
                } else if valued == sizes {
                    out.valued += 1;
                }
                if reached < sizes {
                    out.uncovered += 1;
                }
            }
        }
    }
}

/// Every legal joint plan at the cut, staged one at a time and handed to
/// `visit` (the baseline first; a plan whose staging is Unknown is omitted
/// with the reason, the baseline's Unknown is the decision's). `valued`
/// tells after each visit whether the plan was valued. Returns the
/// resource that ended the enumeration early, if one did (the plans
/// visited before it stand), and the coverage. The baseline must be
/// visited.
fn visit_staged(
    cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, legal: &dyn Fn(&Plan) -> Result<()>, work: &mut dyn SolverWork,
    visit: &mut dyn FnMut(StagedPlan, &mut dyn SolverWork) -> Result<bool>,
) -> Result<(Option<String>, Coverage)> {
    let tick = cut.tick_atoms;
    let (mut core, _) = core_cut_state(cut)?;
    core.market = law.condition;
    let observed = Observable::of(&ModelState { core, phase: [0; 2] });
    let filled = [1i8, -1].map(|side| cut.orders.iter()
        .find(|order| order.side == side && order.resting && order.remaining_lots > 0)
        .map_or(0, |order| u64::try_from(order.filled_lots.max(0)).unwrap_or(0)));
    let domain = CandidateDomain::of(&observed, &law.domain, tick, &CutSizes { cut, filled }, work)?;
    let mut coverage = Coverage {
        plans: u64::try_from(domain.count()).unwrap_or(u64::MAX),
        pairs: u64::try_from(domain.count() - 1 - domain.sides[0].count() - domain.sides[1].count()).unwrap_or(u64::MAX),
        covered_depth_ticks: law.domain.depth.map_or([0; 2], |(queue, limits)| {
            [0, 1].map(|side| limits[side].min(queue.evidence.depth.len() as u64))
        }),
        ..Coverage::default()
    };
    let mut tally = LevelTally::new(&domain, work)?;
    // a0: Keep with an obligation at the cut, Wait without one.
    let baseline_style = if cut.orders.iter().any(|order| order.remaining_lots > 0) || !cut.pending.is_empty() {
        CandidateLabelStyle::Keep
    } else {
        CandidateLabelStyle::Wait
    };
    let stage_cut = StageCut::new(cut, law.condition, law.phases, work)?;
    let mut keep_visited = false;
    let mut ended = None;
    let result = domain.for_each(work, &mut |plan, work| {
        coverage.visited = coverage.visited.saturating_add(1);
        if let Some(level) = tally.level(&domain, plan) {
            level.1 += 1;
        }
        super::inventory::reserve_solver_items::<Change>(work, plan.len())?;
        let changes = materialize(&observed, plan, tick)?;
        let candidate = if changes.is_empty() {
            Candidate { label_style: baseline_style, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false }
        } else {
            core_plan(cut, &changes, work)?
        };
        let keep = candidate.plan.commands.is_empty();
        let staged = if keep {
            None
        } else if !mandate_admits(cut, &candidate.plan) {
            Some(StagedPlan::Omitted(candidate.clone(), "the request quota or mandate does not admit the plan".into()))
        } else {
            legal(&candidate.plan).err().map(|reason| StagedPlan::Omitted(candidate.clone(), reason))
        };
        let staged = match staged {
            Some(omitted) => omitted,
            None => match stage_cut.stage(cut, (!keep).then_some(&candidate.plan), law.phases, work) {
                Ok(mut staged) => {
                    for (state, _) in &mut staged.states {
                        *state = ModelState::normalized(state.core, state.phase, None);
                    }
                    StagedPlan::Staged(candidate, staged)
                }
                Err(reason) if !keep && (exhausted(work) || super::inventory::solver_resource_exhausted(&reason)) => {
                    ended = Some(reason.clone());
                    return Err(reason);
                }
                Err(reason) if reason.starts_with("Unknown") && !keep => StagedPlan::Omitted(candidate, reason),
                Err(reason) => return Err(reason),
            },
        };
        let was_valued = visit(staged, work)?;
        keep_visited |= keep;
        if was_valued {
            coverage.valued = coverage.valued.saturating_add(1);
            if plan.len() == 2 {
                coverage.pairs_valued = coverage.pairs_valued.saturating_add(1);
            }
            if let Some(level) = tally.level(&domain, plan) {
                level.2 += 1;
            }
        }
        Ok(())
    });
    tally.coverage(&mut coverage);
    match result {
        Ok(()) => Ok((None, coverage)),
        Err(reason) if keep_visited && (ended.is_some() || exhausted(work)
            || super::inventory::solver_resource_exhausted(&reason)) => Ok((Some(ended.unwrap_or(reason)), coverage)),
        Err(reason) => Err(reason),
    }
}

/// The decision exposure a release serves: the post-submission states of
/// every legal plan at the cut, each plan's law with weight one. An
/// enumeration ended by the resources is the release's error.
pub(crate) fn exposure(
    cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, legal: &dyn Fn(&Plan) -> Result<()>, work: &mut dyn SolverWork,
) -> Result<Vec<(ModelState, f64)>> {
    let mut points: std::collections::BTreeMap<ModelState, f64> = std::collections::BTreeMap::new();
    let (ended, _) = visit_staged(cut, law, legal, work, &mut |plan, work| {
        if let StagedPlan::Staged(_, staged) = plan {
            let total: f64 = staged.states.iter().map(|(_, mass)| mass).sum();
            for (state, mass) in staged.states {
                if mass > 0.0 {
                    if !points.contains_key(&state) {
                        super::inventory::reserve_solver_items::<(ModelState, f64)>(work, 1)?;
                    }
                    *points.entry(state).or_insert(0.0) += mass / total;
                }
            }
            return Ok(true);
        }
        Ok(false)
    })?;
    if let Some(reason) = ended {
        return Err(reason);
    }
    Ok(points.into_iter().collect())
}

/// Streams valued plans into a selection: the baseline first (its
/// Unknown is the decision's), every other plan's Unknown omits only that
/// plan (§2: a missing value marks only the actions that depend on it).
struct Selector {
    selection: Selection,
    baseline: Option<PlanValue>,
}

impl Selector {
    fn new() -> Self {
        Self { selection: Selection::default(), baseline: None }
    }

    fn omit(&mut self, candidate: Candidate, reason: String, work: &mut dyn SolverWork) -> Result<()> {
        let extra = candidate_heap_bytes(&candidate) + reason.capacity();
        reserve_selection_entry(&mut self.selection.omitted, extra, work)?;
        self.selection.omitted.push((candidate, reason));
        Ok(())
    }

    /// One plan's value or the Unknown that withholds it. Returns whether
    /// the plan was valued.
    fn push(&mut self, candidate: Candidate, value: Result<PlanValue>, work: &mut dyn SolverWork) -> Result<bool> {
        let baseline = candidate.plan.commands.is_empty();
        let value = match value {
            Ok(value) => value,
            Err(reason) if reason.starts_with("Unknown") && !baseline => {
                self.omit(candidate, reason, work)?;
                return Ok(false);
            }
            Err(reason) => return Err(reason),
        };
        let (advantage, error) = match &self.baseline {
            None if baseline => {
                super::inventory::reserve_solver_items::<(usize, f64)>(work, value.weights.len())?;
                self.baseline = Some(value);
                (0.0, 0.0)
            }
            None => return Err("the first candidate is not the baseline".into()),
            Some(_) if baseline => return Err("the baseline is valued twice".into()),
            Some(keep) => advantage(&value, keep)?,
        };
        reserve_selection_entry(&mut self.selection.valued, candidate_heap_bytes(&candidate), work)?;
        self.selection.valued.push(Valued { candidate, advantage, error });
        Ok(true)
    }

    fn finish(mut self, search_ended: Option<String>, coverage: Coverage) -> Selection {
        self.selection.choice = choose(&self.selection.valued);
        self.selection.search_ended = search_ended;
        self.selection.coverage = coverage;
        self.selection
    }
}

/// Value every legal joint plan at the cut and select (module doc).
pub(crate) fn decide(
    cut: &ControlInputs<'_>,
    law: &DecisionLaw<'_>,
    table: &ReleasedTable,
    legal: &dyn Fn(&Plan) -> Result<()>,
    work: &mut dyn SolverWork,
) -> Result<Selection> {
    if table.tick_atoms != cut.tick_atoms {
        return Err("Unknown: the released value table uses another tick".into());
    }
    let reader = table.reader(cut.now_ns)?;
    let mut selector = Selector::new();
    let (ended, coverage) = visit_staged(cut, law, legal, work, &mut |plan, work| {
        match plan {
            StagedPlan::Omitted(candidate, reason) => {
                selector.omit(candidate, reason, work)?;
                Ok(false)
            }
            StagedPlan::Staged(candidate, staged) => {
                let value = reader.read(&staged.states).and_then(|read| score(law.constraints, &staged, read));
                selector.push(candidate, value, work)
            }
        }
    })?;
    Ok(selector.finish(ended, coverage))
}

/// How far two valuations of the same cut on two condition partitions move
/// the action differences (§4 step 3, "同一比较点估计动作差改善"): the
/// largest |A' − A| over plans valued in both, less both numerical errors;
/// 0 when no difference leaves its errors.
pub(crate) fn action_difference_change(before: &Selection, after: &Selection) -> f64 {
    after.valued.iter().filter_map(|refined| {
        let coarse = before.valued.iter().find(|valued| valued.candidate == refined.candidate)?;
        Some((refined.advantage - coarse.advantage).abs() - refined.error - coarse.error)
    }).fold(0.0, f64::max)
}

/// One solve of the release at the cut on a condition partition: the
/// decision on it, its leaves, and what it cost.
pub(crate) type PartitionSolve = (Result<(Selection, crate::control::condition::ConditionLeaves)>, std::time::Duration);

/// §4 step 3, residual refinement of the condition leaves from `coarse`
/// (the decision, leaves and cost of the first solve). Each round solves
/// every observed-quantile split of the current leaves with the same
/// comparison point (the decision accepted so far) and keeps the split
/// whose action differences move most beyond both numerical errors per
/// second of compute (`action_difference_change` / cost); a round where
/// none moves any ends the refinement. A candidate is solved only while
/// the time left covers three more of the last cost (it, another, and the
/// final refinement); a candidate whose law or value is Unknown informs
/// nothing. Returns the accepted partition.
pub(crate) fn refine_condition_partition(
    parameters: &crate::joint::hawkes::Parameters,
    coarse: (Selection, crate::control::condition::ConditionLeaves, std::time::Duration),
    solve: &mut dyn FnMut(&crate::control::condition::ConditionPartition, &mut dyn SolverWork) -> PartitionSolve,
    work: &mut dyn SolverWork,
) -> Result<crate::control::condition::ConditionPartition> {
    let (mut selection, mut leaves, mut cost) = coarse;
    loop {
        let mut best: Option<(f64, Selection, crate::control::condition::ConditionLeaves)> = None;
        for (leaf, axis, threshold) in leaves.quantile_splits(parameters)? {
            let Some(left) = work.time_left() else { break };
            if left < cost.saturating_mul(3) {
                break;
            }
            let mut split = leaves.clone();
            split.split(parameters, leaf, axis, threshold)?;
            let (solved, spent) = solve(&split.partition(), work);
            cost = spent;
            let Ok((refined, refined_leaves)) = solved else { continue };
            let gain = action_difference_change(&selection, &refined) / cost.as_secs_f64().max(f64::MIN_POSITIVE);
            if gain > 0.0 && best.as_ref().is_none_or(|(best_gain, ..)| gain > *best_gain) {
                best = Some((gain, refined, refined_leaves));
            }
        }
        let Some((_, refined, refined_leaves)) = best else { break };
        selection = refined;
        leaves = refined_leaves;
    }
    Ok(leaves.partition())
}

/// Two selections of the same cut at two inventories of its unbooked
/// support: a plan valued at both keeps the enclosure of its least
/// advantage; a plan valued at only one is omitted. The choice is the
/// largest positive lower bound.
pub(crate) fn least_over_support(first: Selection, second: Selection) -> Selection {
    let mut omitted = first.omitted;
    omitted.extend(second.omitted);
    let mut valued = Vec::with_capacity(first.valued.len());
    let mut other = second.valued;
    for plan in first.valued {
        match other.iter().position(|candidate| candidate.candidate == plan.candidate) {
            Some(index) => {
                let at = other.swap_remove(index);
                let lower = plan.bound().min(at.bound());
                let upper = (plan.advantage + plan.error).min(at.advantage + at.error);
                let advantage = lower * 0.5 + upper * 0.5;
                let error = (advantage - lower).max(upper - advantage).next_up();
                valued.push(Valued { candidate: plan.candidate, advantage, error });
            }
            None => omitted.push((plan.candidate, "not valued at every inventory of the unbooked support".into())),
        }
    }
    omitted.extend(other.into_iter()
        .map(|plan| (plan.candidate, "not valued at every inventory of the unbooked support".into())));
    let mut unique: Vec<(Candidate, String)> = Vec::with_capacity(omitted.len());
    for (candidate, reason) in omitted {
        if !unique.iter().any(|(seen, _)| *seen == candidate) {
            unique.push((candidate, reason));
        }
    }
    let omitted = unique;
    let choice = choose(&valued);
    Selection {
        valued, omitted, choice, search_ended: first.search_ended.or(second.search_ended),
        coverage: first.coverage.least(second.coverage),
    }
}

/// The advantage interval of a valued plan as the decision records it.
pub(crate) fn advantage_interval(valued: &Valued) -> Result<Interval> {
    Interval::new(valued.advantage - valued.error, valued.advantage + valued.error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::generator::tests::base;
    use crate::control::kernel::joint_fill;
    use crate::control::reward::{REQUESTS, ValueVector};
    use std::collections::BTreeSet;

    fn joint(legs: Vec<JointLeg>) -> Candidate {
        let commands = legs.iter().enumerate().map(|(index, leg)| Command {
            id: index as u64 + 1,
            after_ack: Vec::new(),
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

    /// §8: the constraint prices of the walk-through (one request costs .0001 USDC).
    fn constraints() -> OperatingConstraints {
        let mut resources = vec![0.0; crate::control::reward::RESOURCE_DIMENSIONS.len()];
        resources[REQUESTS] = 0.0001;
        OperatingConstraints { running_risk: 0.0, resources }
    }

    /// S_a with `requests` sent now and its value read on one row.
    fn staged_read(requests: f64, value: f64, row: usize, span_error: f64) -> (Staged, ValueRead) {
        let mut immediate = ValueVector::zero();
        immediate.resources[REQUESTS] = Interval::point(requests);
        let staged = Staged { states: vec![(base(), 1.0)], immediate, error: 0.0 };
        (staged, ValueRead { value, weights: vec![(row, 1.0)], span_error, span: 0.01 })
    }

    fn select(plans: Vec<(Candidate, Result<(f64, f64)>)>) -> Result<Selection> {
        let constraints = constraints();
        let mut selector = Selector::new();
        let mut work = usize::MAX;
        for (row, (candidate, read)) in plans.into_iter().enumerate() {
            let requests = candidate.plan.commands.len() as f64;
            let value = read.and_then(|(value, span_error)| {
                let (staged, read) = staged_read(requests, value, row, span_error);
                score(&constraints, &staged, read)
            });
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
    }

    /// §8 positive opportunity (X = 100, bid 99.99 / ask 100.01): with
    /// Q − Q(Wait) = .00180, .00095, .00375 for Bid, Ask, Both (request
    /// cost included) and ε = .00005, the production score chooses both
    /// sides. The values read hold everything but the requests sent now.
    #[test]
    fn positive_opportunity_posts_both_sides() {
        let selection = select(vec![
            (baseline(), Ok((0.0, 0.00005))),
            (joint(vec![bid(9999)]), Ok((0.00190, 0.00005))),
            (joint(vec![ask(10001)]), Ok((0.00105, 0.00005))),
            (joint(vec![bid(9999), ask(10001)]), Ok((0.00395, 0.00005))),
        ]).unwrap();
        let advantages: Vec<f64> = selection.valued.iter().map(|plan| plan.advantage).collect();
        for (got, want) in advantages.iter().zip([0.0, 0.00180, 0.00095, 0.00375]) {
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
            (joint(vec![ask(10001)]), Ok((0.0001, 0.00005))),
            (joint(vec![bid(9999), ask(10001)]), Ok((0.0001, 0.00005))),
        ]).unwrap();
        // The ask's A = 0 after its request and the pair's is negative.
        assert!(selection.valued.iter().skip(1).all(|plan| plan.bound() <= 0.0));
        assert_eq!(selection.choice, None);
    }

    /// §8 Keep versus re-queueing at the same spread: the requeued order's
    /// continuation is .0011 lower (T = .40, C = −.0008 against .55,
    /// −.0012) and it pays one request: Keep is .0012 better and stays.
    #[test]
    fn good_queue_keeps() {
        let keep = Candidate { label_style: CandidateLabelStyle::Keep, ..baseline() };
        let selection = select(vec![
            (keep, Ok((0.0030, 0.00001))),
            (joint(vec![JointLeg::Amend { order_id: 7, price_ticks: 9999, total_lots: 1 }]), Ok((0.0019, 0.00001))),
        ]).unwrap();
        assert!((selection.valued[1].advantage + 0.0012).abs() < 1e-12);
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

    /// Unbooked fills: a plan valued at every inventory of the support
    /// keeps its least B; one valued at only one is omitted.
    #[test]
    fn unbooked_support_takes_the_least_b() {
        let both = joint(vec![bid(9999), ask(10001)]);
        let one = joint(vec![bid(9999)]);
        let first = Selection {
            valued: vec![valued(baseline(), 0.0, 0.0), valued(both.clone(), 0.0030, 0.0010), valued(one.clone(), 0.0040, 0.0001)],
            ..Selection::default()
        };
        let second = Selection {
            valued: vec![valued(baseline(), 0.0, 0.0), valued(both.clone(), 0.0010, 0.0005)],
            ..Selection::default()
        };
        let merged = least_over_support(first, second);
        assert_eq!(merged.valued.len(), 2);
        assert!((merged.valued[1].bound() - 0.0005).abs() < 1e-15 && merged.valued[1].bound() <= 0.0005);
        assert_eq!(merged.omitted.len(), 1);
        assert_eq!(merged.choice, Some(1));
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
}
