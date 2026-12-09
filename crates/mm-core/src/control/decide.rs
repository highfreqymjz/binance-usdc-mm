//! The live decision on the one published value (final design §2, §5.1;
//! #407 A3): every legal joint plan at the cut — Keep, and per side Post,
//! Cancel or Amend at every passive price with a law (inside the spread, at
//! the best, behind it within the depth domain) with every legal size
//! (`reference::for_each_candidate`, streamed direct enumeration) — is staged
//! (`pipeline::stage`: the post-submission state law S_a and the reward j_a
//! of its requests) and valued on the release table:
//!
//!   Q(a) = j_a + Σ_j w_a(j) V_j(now),   A(a) = Q(a) − Q(Keep),
//!   ε(a) = ‖w_a − w_Keep‖₁ E_V / 2 + (e_a + e_Keep)·span(V) + rounding,
//!   B(a) = A(a) − ε(a),
//!
//! E_V the span error of the values read (tails, interpolation), e the
//! staged phase posteriors' truncation mass. The plan of largest positive
//! B is chosen; with none, Keep. ε is numerical only: the reward
//! enclosures of the model are not an approximation of it (the release
//! publishes them apart, `publication::ReleasedPiece::enclosure`).

use super::interval::Interval;
use super::inventory::SolverWork;
use super::kernel::generator::{ModelState, Observable};
use super::kernel::joint_fill::{Change, CommandKind};
use super::pipeline::{CommandPhases, StageCut, Staged, core_cut_state};
use super::publication::ReleasedTable;
use super::reference::{Domain, for_each_candidate, materialize};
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

/// One valued plan.
#[derive(Clone, Debug)]
pub(crate) struct Valued {
    pub candidate: Candidate,
    /// A(a) and ε(a) against Keep (0 and 0 for Keep itself).
    pub advantage: f64,
    pub error: f64,
}

impl Valued {
    pub(crate) fn bound(&self) -> f64 {
        self.advantage - self.error
    }
}

/// Candidates not valued, with the reason.
#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    /// Keep first.
    pub valued: Vec<Valued>,
    pub omitted: Vec<(Candidate, String)>,
    /// Index into `valued` of the largest positive B; None: Keep.
    pub choice: Option<usize>,
    /// The resource that ended the enumeration before every plan was
    /// visited: the plans valued before it keep their B.
    pub search_ended: Option<String>,
}

/// Admit the next growth before retaining a streamed search result.
fn reserve_selection_entry<T>(entries: &mut Vec<T>, work: &mut dyn SolverWork) -> Result<()> {
    if entries.len() == entries.capacity() {
        let capacity = entries.capacity().checked_mul(2).unwrap_or(usize::MAX).max(4);
        let additional = capacity.checked_sub(entries.len()).ok_or("selection capacity overflow")?;
        super::inventory::reserve_solver_items::<T>(work, capacity)?;
        entries.try_reserve_exact(additional).map_err(|_| "solver resource exhausted: retained search results")?;
    }
    Ok(())
}

/// Whether `work` has run out: its units or its time.
fn exhausted(work: &dyn SolverWork) -> bool {
    work.remaining() == 0 || work.time_left().is_some_and(|left| left.is_zero())
}

/// The Core plan of a relative plan at the cut: model Send changes mapped
/// to Core commands with fresh Core order and command identities.
fn core_plan(cut: &ControlInputs<'_>, changes: &[Change]) -> Result<Candidate> {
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
                let order = cut.orders.iter()
                    .find(|order| order.order_id == command.key.id && order.generation == previous_generation)
                    .ok_or("an amendment names no Core order generation")?;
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

/// Whether the cut's mandate admits a plan's commands: per-side Post
/// capacity, Amend and Cancel permissions, and the request windows'
/// remaining admissions per operation (final design §2.2 hard legal
/// domain; `ControlInputs::admitted`). The engine's quote gate checks the
/// rest through `legal`.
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
        Action::Post { side, lots, .. } => {
            let capacity = if *side > 0 { cut.bid_lots } else { cut.ask_lots };
            capacity.is_some_and(|capacity| *lots <= capacity)
        }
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

/// Every legal joint plan at the cut, staged one at a time and handed to
/// `visit` (Keep first; a plan whose staging is Unknown is omitted with the
/// reason, Keep's Unknown is the decision's). Returns the resource that
/// ended the enumeration early, if one did: the plans visited before it
/// stand. Keep must be visited.
fn visit_staged(
    cut: &ControlInputs<'_>, law: &DecisionLaw<'_>, legal: &dyn Fn(&Plan) -> Result<()>, work: &mut dyn SolverWork,
    visit: &mut dyn FnMut(StagedPlan, &mut dyn SolverWork) -> Result<()>,
) -> Result<Option<String>> {
    let tick = cut.tick_atoms;
    let (mut core, _) = core_cut_state(cut)?;
    core.market = law.condition;
    let observed = Observable::of(&ModelState { core, phase: [0; 2] });
    let stage_cut = StageCut::new(cut, law.condition, law.phases, work)?;
    let mut keep_visited = false;
    let mut ended = None;
    let result = for_each_candidate(&observed, &law.domain, tick, work, &mut |plan, work| {
        let changes = materialize(&observed, plan, tick)?;
        let candidate = if changes.is_empty() {
            Candidate { label_style: CandidateLabelStyle::Keep, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false }
        } else {
            core_plan(cut, &changes)?
        };
        let keep = candidate.plan.commands.is_empty();
        if !keep {
            if !mandate_admits(cut, &candidate.plan) {
                return visit(StagedPlan::Omitted(candidate, "the mandate does not admit the plan".into()), work);
            }
            if let Err(reason) = legal(&candidate.plan) {
                return visit(StagedPlan::Omitted(candidate, reason), work);
            }
        }
        match stage_cut.stage(cut, (!keep).then_some(&candidate.plan), law.phases, work) {
            Ok(mut staged) => {
                for (state, _) in &mut staged.states {
                    *state = ModelState::normalized(state.core, state.phase, None);
                }
                visit(StagedPlan::Staged(candidate, staged), work)?;
                keep_visited |= keep;
                Ok(())
            }
            Err(reason) if !keep && (exhausted(work) || super::inventory::solver_resource_exhausted(&reason)) => {
                ended = Some(reason.clone());
                Err(reason)
            }
            Err(reason) if reason.starts_with("Unknown") && !keep => visit(StagedPlan::Omitted(candidate, reason), work),
            Err(reason) => Err(reason),
        }
    });
    match result {
        Ok(()) => Ok(None),
        Err(reason) if keep_visited && (ended.is_some() || exhausted(work)
            || super::inventory::solver_resource_exhausted(&reason)) => Ok(Some(ended.unwrap_or(reason))),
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
    let ended = visit_staged(cut, law, legal, work, &mut |plan, _| {
        if let StagedPlan::Staged(_, staged) = plan {
            let total: f64 = staged.states.iter().map(|(_, mass)| mass).sum();
            for (state, mass) in staged.states {
                if mass > 0.0 {
                    *points.entry(state).or_insert(0.0) += mass / total;
                }
            }
        }
        Ok(())
    })?;
    if let Some(reason) = ended {
        return Err(reason);
    }
    Ok(points.into_iter().collect())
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
    let mut selection = Selection::default();
    let mut keep: Option<(f64, Vec<(usize, f64)>, f64, f64)> = None;
    selection.search_ended = visit_staged(cut, law, legal, work, &mut |plan, work| {
        let (candidate, staged) = match plan {
            StagedPlan::Staged(candidate, staged) => (candidate, staged),
            StagedPlan::Omitted(candidate, reason) => {
                reserve_selection_entry(&mut selection.omitted, work)?;
                selection.omitted.push((candidate, reason));
                return Ok(());
            }
        };
        let read = match reader.read(&staged.states) {
            Ok(read) => read,
            Err(reason) if reason.starts_with("Unknown") && !candidate.plan.commands.is_empty() => {
                reserve_selection_entry(&mut selection.omitted, work)?;
                selection.omitted.push((candidate, reason));
                return Ok(());
            }
            Err(reason) => return Err(reason),
        };
        let immediate = law.constraints.score(&staged.immediate)?;
        let q = immediate.midpoint() + read.value;
        let rounding_scale = immediate.width() / 2.0;
        match &keep {
            None => {
                if !candidate.plan.commands.is_empty() {
                    return Err("the first candidate is not Keep".into());
                }
                keep = Some((q, read.weights.clone(), read.span_error, staged.error * read.span));
                reserve_selection_entry(&mut selection.valued, work)?;
                selection.valued.push(Valued { candidate, advantage: 0.0, error: 0.0 });
            }
            Some((keep_q, keep_weights, keep_span_error, keep_truncation)) => {
                let span_error = read.span_error.max(*keep_span_error);
                let other = staged.error * read.span + keep_truncation + rounding_scale
                    + 4.0 * EPS * (q.abs() + keep_q.abs());
                let error = action_difference_error(&read.weights, keep_weights, span_error, other)?;
                reserve_selection_entry(&mut selection.valued, work)?;
                selection.valued.push(Valued {
                    candidate, advantage: q - keep_q, error,
                });
            }
        }
        Ok(())
    })?;
    selection.choice = selection.valued.iter().enumerate().skip(1)
        .filter(|(_, valued)| valued.bound() > 0.0)
        .max_by(|a, b| a.1.bound().total_cmp(&b.1.bound()))
        .map(|(index, _)| index);
    Ok(selection)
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
        let candidates = match leaves.quantile_splits(parameters, work) {
            Ok(candidates) => candidates,
            Err(reason) if super::inventory::solver_resource_exhausted(&reason) => break,
            Err(reason) => return Err(reason),
        };
        for (leaf, axis, threshold) in candidates {
            let Some(left) = work.time_left() else { break };
            if left < cost.saturating_mul(3) {
                break;
            }
            // A candidate's cost is its re-segmentation and its solve.
            let began = std::time::Instant::now();
            let mut split = leaves.clone();
            match split.split(parameters, leaf, axis, threshold, work) {
                Ok(_) => {}
                Err(reason) if super::inventory::solver_resource_exhausted(&reason) => break,
                Err(reason) => return Err(reason),
            }
            let (solved, _) = solve(&split.partition(), work);
            cost = began.elapsed();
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
    let choice = valued.iter().enumerate().skip(1)
        .filter(|(_, valued)| valued.bound() > 0.0)
        .max_by(|a, b| a.1.bound().total_cmp(&b.1.bound()))
        .map(|(index, _)| index);
    Selection { valued, omitted, choice, search_ended: first.search_ended.or(second.search_ended) }
}

/// The advantage interval of a valued plan as the decision records it.
pub(crate) fn advantage_interval(valued: &Valued) -> Result<Interval> {
    Interval::new(valued.advantage - valued.error, valued.advantage + valued.error)
}
