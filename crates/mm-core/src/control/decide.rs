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
use super::pipeline::{CommandPhases, Staged, core_cut_state, stage};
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
    pub domain: Domain,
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
        match stage(cut, law.condition, (!keep).then_some(&candidate.plan), law.phases, work) {
            Ok(mut staged) => {
                for (state, _) in &mut staged.states {
                    *state = ModelState::normalized(state.core, state.phase, None);
                }
                keep_visited |= keep;
                visit(StagedPlan::Staged(candidate, staged), work)
            }
            Err(reason) if !keep && exhausted(work) => {
                ended = Some(reason.clone());
                Err(reason)
            }
            Err(reason) if reason.starts_with("Unknown") && !keep => visit(StagedPlan::Omitted(candidate, reason), work),
            Err(reason) => Err(reason),
        }
    });
    match result {
        Ok(()) => Ok(None),
        Err(reason) if keep_visited && (ended.is_some() || exhausted(work)) => Ok(Some(ended.unwrap_or(reason))),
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
    let mut selection = Selection::default();
    let mut keep: Option<(f64, Vec<(usize, f64)>, f64, f64)> = None;
    selection.search_ended = visit_staged(cut, law, legal, work, &mut |plan, _| {
        let (candidate, staged) = match plan {
            StagedPlan::Staged(candidate, staged) => (candidate, staged),
            StagedPlan::Omitted(candidate, reason) => {
                selection.omitted.push((candidate, reason));
                return Ok(());
            }
        };
        let read = match table.read(&staged.states, cut.now_ns) {
            Ok(read) => read,
            Err(reason) if reason.starts_with("Unknown") && !candidate.plan.commands.is_empty() => {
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
                selection.valued.push(Valued { candidate, advantage: 0.0, error: 0.0 });
            }
            Some((keep_q, keep_weights, keep_span_error, keep_truncation)) => {
                let span_error = read.span_error.max(*keep_span_error);
                let other = staged.error * read.span + keep_truncation + rounding_scale
                    + 4.0 * EPS * (q.abs() + keep_q.abs());
                let error = action_difference_error(&read.weights, keep_weights, span_error, other)?;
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
/// support: a plan valued at both keeps the valuation of least B; a plan
/// valued at only one is omitted; the choice is the largest positive
/// least B.
pub(crate) fn least_over_support(first: Selection, second: Selection) -> Selection {
    let mut omitted = first.omitted;
    omitted.extend(second.omitted);
    let mut valued = Vec::with_capacity(first.valued.len());
    let mut other = second.valued;
    for plan in first.valued {
        match other.iter().position(|candidate| candidate.candidate == plan.candidate) {
            Some(index) => {
                let at = other.swap_remove(index);
                valued.push(if at.bound() < plan.bound() { at } else { plan });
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::kernel::end_to_end_tests::{NOW, cut, facts};
    use crate::control::kernel::generator::tests::economics;
    use crate::control::kernel::phases::PhaseLaw;
    use crate::control::publication::{ReleaseInputs, build, tests::{disposal_economics, law}};
    use crate::control::reference::ReferencePolicy;

    /// From a flat cut with frequent fills, the release built on the
    /// cut's own decision exposure values every legal joint plan; the
    /// chosen plan has the largest positive B and quotes both sides (the
    /// round trip earns the spread less fees and requests), Keep is the
    /// baseline with A = 0, and every valued plan's B ≤ its A.
    /// Action differences move between two partitions only beyond both
    /// numerical errors; a plan valued on one partition only is no
    /// comparison point.
    #[test]
    fn a_refinement_counts_only_action_differences_beyond_their_errors() {
        let plan = |order: usize| Candidate {
            label_style: CandidateLabelStyle::Action,
            kind: CandidateKind::Cancel { order_id: order as u64 },
            plan: crate::joint::control::Plan { commands: Vec::new() },
            risk_increasing: false,
        };
        let selection = |values: &[(usize, f64, f64)]| Selection {
            valued: values.iter().map(|&(commands, advantage, error)| Valued { candidate: plan(commands), advantage, error }).collect(),
            omitted: Vec::new(), choice: None, search_ended: None,
        };
        let coarse = selection(&[(0, 0.0, 0.0), (1, 0.010, 0.001), (2, 0.020, 0.001)]);
        assert_eq!(action_difference_change(&coarse, &selection(&[(0, 0.0, 0.0), (1, 0.0115, 0.001), (2, 0.020, 0.001)])), 0.0);
        let moved = action_difference_change(&coarse, &selection(&[(0, 0.0, 0.0), (1, 0.010, 0.001), (2, 0.025, 0.001), (3, 1.0, 0.0)]));
        assert!((moved - 0.003).abs() < 1e-15, "{moved}");
    }

    #[test]
    fn decision_on_the_release_quotes_both_sides_where_the_round_trip_pays() {
        let facts = facts([0, 0]);
        let cut = cut(&facts, 0, Vec::new(), Vec::new());
        let unanswered: std::result::Result<PhaseLaw, String> =
            Ok(PhaseLaw { immediate: [0.0; 3], phases: Vec::new(), breakpoints: Vec::new() });
        let phases = CommandPhases { laws: [&unanswered, &unanswered, &unanswered] };
        let constraints = OperatingConstraints { running_risk: 0.5, resources: vec![0.25, 0.0] };
        let decision_law = DecisionLaw {
            phases: &phases, condition: 0, domain: Domain { quote_sides: [true; 2], maximum_inventory_lots: 1, behind_ticks: [0; 2] },
            constraints: &constraints,
        };
        let legal = |_: &Plan| Ok(());
        let exposure = exposure(&cut, &decision_law, &legal, &mut usize::MAX.clone()).unwrap();
        // Keep, 2 bid prices, 2 ask prices, and the non-crossing pairs.
        assert!(exposure.len() > 4);
        let ordinary = economics(&facts.contract, &constraints);
        let disposal = disposal_economics(&facts.contract);
        let events = law(5.0, true);
        let inputs = ReleaseInputs {
            law: &events, economics: &ordinary, disposal_economics: &disposal, contract: &facts.contract,
            exposure: &exposure, now_ns: NOW, operating_end_ns: NOW + 20_000_000_000, cutoff_ns: NOW + 20_000_000_000,
            funding: &[], after_cutoff: None, budget: 1e-3,
            domain: Domain { quote_sides: [true; 2], maximum_inventory_lots: 1, behind_ticks: [0; 2] }, reference: ReferencePolicy::default(),
        };
        let published = build(&inputs, &mut usize::MAX.clone()).unwrap();
        let table = published.table(1, &constraints, &crate::control::condition::ConditionPartition::coarse(1)).unwrap();
        let selection = decide(&cut, &decision_law, &table, &legal, &mut usize::MAX.clone()).unwrap();
        assert!(selection.omitted.is_empty(), "{:?}", selection.omitted);
        assert!(matches!(selection.valued[0].candidate.kind, CandidateKind::Keep));
        assert_eq!((selection.valued[0].advantage, selection.valued[0].error), (0.0, 0.0));
        assert!(selection.valued.iter().all(|valued| valued.error >= 0.0 && valued.bound() <= valued.advantage));
        let chosen = &selection.valued[selection.choice.expect("a positive plan")];
        let best = selection.valued.iter().skip(1).map(Valued::bound).fold(f64::NEG_INFINITY, f64::max);
        assert_eq!(chosen.bound(), best);
        let CandidateKind::Joint { legs } = &chosen.candidate.kind else { panic!("{:?}", chosen.candidate) };
        assert!(legs.len() == 2 && legs.iter().all(|leg| matches!(leg, JointLeg::Post { .. })), "{legs:?}");
        // Core identities: fresh order and command ids from the cut.
        let ids: Vec<u64> = chosen.candidate.plan.commands.iter().map(|command| command.id).collect();
        assert_eq!(ids, vec![10, 11]);
    }

    /// Residual refinement on exposure at λ = 0.8 (3 s), 1.7, 2.5: a solve
    /// whose action difference grows with the leaves accepts the split at
    /// the weighted median (1.7), then the next (2.5), and stops when no
    /// split is left; one whose action differences do not leave their
    /// errors keeps the coarse partition; so do a deadline below three
    /// solves and a solve that is Unknown.
    #[test]
    fn residual_refinement_keeps_splits_that_move_the_action_differences() {
        use crate::control::condition::{ConditionLeaves, ConditionPartition};
        use crate::control::model::{ConditionExposurePoint, ConditionalExposureEvidence, Watermark};
        struct Deadline(Option<std::time::Duration>);
        impl SolverWork for Deadline {
            fn remaining(&self) -> usize { usize::MAX }
            fn charge(&mut self, _: usize) -> Result<()> { Ok(()) }
            fn reserve(&mut self, _: usize) -> Result<()> { Ok(()) }
            fn time_left(&self) -> Option<std::time::Duration> { self.0 }
        }
        let law = crate::control::condition::tests::law(0.5);
        let mut evidence = ConditionalExposureEvidence::empty("cd".repeat(32), Watermark { sequence: 1, chain_sha256: "ab".repeat(32) });
        for (h, seconds) in [(0.6, 3.0), (2.4, 1.0), (4.0, 1.0)] {
            evidence.points.push(ConditionExposurePoint { memory: vec![vec![h]], features: vec![1.0], seconds, events: Vec::new() });
        }
        evidence.covered_seconds = 5.0;
        let plan = Candidate {
            label_style: CandidateLabelStyle::Action, kind: CandidateKind::Cancel { order_id: 1 },
            plan: crate::joint::control::Plan { commands: Vec::new() }, risk_increasing: false,
        };
        let keep = Candidate { label_style: CandidateLabelStyle::Keep, kind: CandidateKind::Keep, plan: Plan::default(), risk_increasing: false };
        // A(plan) = slope × leaves, error 0.1 each.
        let solve_with = |slope: f64, unknown: bool| {
            let (evidence, law, plan, keep) = (evidence.clone(), law.clone(), plan.clone(), keep.clone());
            move |partition: &ConditionPartition, _: &mut dyn SolverWork| -> PartitionSolve {
                let solved = (|| {
                    if unknown {
                        return Err("Unknown: test".into());
                    }
                    let leaves = ConditionLeaves::from_evidence(&law, &evidence, partition)?;
                    let advantage = slope * partition.boxes.len() as f64;
                    Ok((Selection {
                        valued: vec![
                            Valued { candidate: keep.clone(), advantage: 0.0, error: 0.0 },
                            Valued { candidate: plan.clone(), advantage, error: 0.1 },
                        ],
                        omitted: Vec::new(), choice: None, search_ended: None,
                    }, leaves))
                })();
                (solved, std::time::Duration::from_millis(10))
            }
        };
        let coarse_partition = ConditionPartition::coarse(1);
        let start = |slope: f64| {
            let (selection, leaves) = solve_with(slope, false)(&coarse_partition, &mut Deadline(None)).0.unwrap();
            (selection, leaves, std::time::Duration::from_millis(10))
        };
        let ample = || Deadline(Some(std::time::Duration::from_secs(10)));
        let refined = refine_condition_partition(&law, start(1.0), &mut solve_with(1.0, false), &mut ample()).unwrap();
        assert_eq!(refined.boxes.len(), 3);
        assert_eq!(ConditionLeaves::from_evidence(&law, &evidence, &refined).unwrap().leaves.len(), 3);
        // |ΔA| = 0.1 per split does not leave the errors 0.1 + 0.1.
        let flat = refine_condition_partition(&law, start(0.1), &mut solve_with(0.1, false), &mut ample()).unwrap();
        assert_eq!(flat, coarse_partition);
        // 25 ms left is less than three 10 ms solves.
        let short = refine_condition_partition(
            &law, start(1.0), &mut solve_with(1.0, false), &mut Deadline(Some(std::time::Duration::from_millis(25))),
        ).unwrap();
        assert_eq!(short, coarse_partition);
        let unknown = refine_condition_partition(&law, start(1.0), &mut solve_with(1.0, true), &mut ample()).unwrap();
        assert_eq!(unknown, coarse_partition);
        // Without a deadline there is no time to refine in.
        let unbounded = refine_condition_partition(&law, start(1.0), &mut solve_with(1.0, false), &mut Deadline(None)).unwrap();
        assert_eq!(unbounded, coarse_partition);
    }
}
