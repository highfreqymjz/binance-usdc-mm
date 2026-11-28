use super::*;
use crate::joint::wealth::{RewardProjection, represented_rewards};
use crate::risk::PathRiskEvent;

#[derive(Clone, Copy)]
pub(super) struct Evaluation {
    pub wealth: Interval,
    pub maker_notional: Interval,
    pub risk: Option<Interval>,
    pub loss_touch: Option<Interval>,
    pub approximated_mass: Interval,
    pub transition_error_unresolved: bool,
    maker_bound_unresolved: bool,
    latest_flat_time: Option<f64>,
}

pub(super) struct EvaluatedContinuation {
    pub value: Evaluation,
    pub graph: std::sync::Arc<qvi::ModeledContinuation>,
    pub sha256: String,
}

impl Evaluation {
    fn snapshot(&self) -> qvi::ContinuationValue {
        qvi::ContinuationValue {
            wealth: self.wealth,
            maker_notional: self.maker_notional,
            hard_breach: self.risk,
            loss_touch: self.loss_touch,
            approximated_mass: self.approximated_mass,
            transition_error_unresolved: self.transition_error_unresolved,
            maker_bound_unresolved: self.maker_bound_unresolved,
            latest_flat_time: self.latest_flat_time(),
        }
    }

    pub(super) fn has_value_bounds(&self) -> bool {
        self.approximated_mass.upper == 0.0 && !self.transition_error_unresolved
    }

    /// Every represented path is closed or has a certified flat wait by
    /// this time. A timed transition enclosure is required on every edge.
    pub(super) fn latest_flat_time(&self) -> Option<f64> {
        self.has_value_bounds().then_some(self.latest_flat_time).flatten()
    }

    pub(super) fn maker_notional_bound(&self) -> Option<Interval> {
        (!self.maker_bound_unresolved).then_some(self.maker_notional)
    }
}

fn mass(row: &qvi::SparseAction<JointPosterior>) -> Result<Interval> {
    let mut total = Interval::point(0.0);
    for outcome in &row.outcomes {
        if !outcome.probability.is_finite() || outcome.probability < 0.0 {
            return Err("invalid wealth transition mass".into());
        }
        total = total.add(Interval::point(outcome.probability))?;
    }
    if total.lower > 1.0 + 1e-10 || total.upper < 1.0 - 1e-10 {
        return Err("incomplete wealth transition".into());
    }
    Ok(total)
}

struct Continuation {
    action: String,
    row: qvi::SparseAction<JointPosterior>,
    total: Interval,
    closed: Option<ClosedContinuation>,
}

#[derive(Clone)]
struct ClosedContinuation {
    value: Evaluation,
    boundary: qvi::ContinuationBoundary,
}

/// Select a reference from common observable information. A better protected
/// continuation can replace the incumbent only when its enclosed terminal
/// wealth, Maker notional and loss risk support that choice.
fn baseline(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
) -> Result<(Continuation, bool, f64)> {
    let end = policy.business_end();
    let time = state.time;
    let remaining = end - time;
    let exit = policy.exit();
    let mut best = None::<(Continuation, bool, f64)>;
    let mut baseline_review = None;
    for id in policy.paired_menu(state, false)? {
        qvi::check_decision_cancellation()?;
        let row = policy.reference_review(remaining, state, &id, &mut baseline_review)
            .and_then(|(flow, review)| {
                let (row, _) = policy.paired_row(state, &id, flow, false, review)?;
                Ok((row, flow, review))
            });
        let (row, flow, review) = match row {
            Ok(result) => result,
            Err(reason) if qvi::outside_value_support(&reason) => continue,
            Err(reason) => return Err(reason),
        };
        let total = mass(&row)?;
        for outcome in &row.outcomes {
            exit.kernel.validate_state(outcome.state.time, &outcome.state)?;
        }
        let closed = (|| -> Result<Option<ClosedContinuation>> {
            if !row.first_arrival_law.numerically_exact() {
                return Ok(None);
            }
            let [outcome] = row.outcomes.as_slice() else {
                return Err("exact reference timer lacks a unique successor".into());
            };
            let state = &outcome.state;
            if outcome.probability != 1.0 || !outcome.observation.is_silent_timer() || state.time <= time {
                return Err("invalid exact reference timer successor".into());
            }
            let (settled, gain) = certified_closure(&exit, state, end)?;
            let boundary = if settled {
                qvi::ContinuationBoundary::Settled
            } else if let Some(wealth_increment) = gain {
                qvi::ContinuationBoundary::FlatWait { wealth_increment }
            } else {
                return Ok(None);
            };
            let value = leaf(policy, state, settled, gain, true)?;
            Ok(value.loss_touch.is_some().then_some(ClosedContinuation { value, boundary }))
        })()?;
        let improve = best.as_ref().is_none_or(|(old, _, _)| {
            closed.as_ref().zip(old.closed.as_ref()).is_some_and(|(new, old)| {
                let value = &new.value;
                let old = &old.value;
                value.wealth.lower >= old.wealth.upper
                    && value.loss_touch.zip(old.loss_touch)
                        .is_some_and(|(loss, old_loss)| loss.upper <= old_loss.lower)
                    && (strictly_above(value.maker_notional, old.maker_notional)
                        || (value.maker_notional.lower == value.maker_notional.upper
                            && value.maker_notional == old.maker_notional
                            && strictly_above(value.wealth, old.wealth)))
            })
        });
        if improve {
            let selected = Continuation { action: id, row, total, closed };
            if selected.closed.is_none() {
                return Ok((selected, flow, review));
            }
            best = Some((selected, flow, review));
        }
    }
    best.ok_or_else(|| qvi::OUTSIDE_SUPPORT.into())
}

/// Add all three values from the same successor under the same weight.
impl Evaluation {
    fn zero(policy: &WindowPolicy<'_>) -> Self {
        let zero = Interval::point(0.0);
        let risk = policy.runtime.law.path_risk.as_ref().map(|_| zero);
        Self {
            wealth: zero,
            maker_notional: zero,
            risk,
            loss_touch: risk,
            approximated_mass: zero,
            transition_error_unresolved: false,
            maker_bound_unresolved: false,
            latest_flat_time: Some(0.0),
        }
    }

    fn add_weighted(
        &mut self,
        other: &Self,
        weight: Interval,
        include_risk: bool,
        frozen_maker: Option<Interval>,
    ) -> Result<()> {
        let risk = |value: Option<Interval>, other: Option<Interval>| {
            value.zip(other).map(|(value, other)| value.add(weight.mul(other)?)).transpose()
        };
        self.wealth = self.wealth.add(weight.mul(other.wealth)?)?;
        let maker = frozen_maker.unwrap_or(other.maker_notional);
        self.maker_notional = self.maker_notional.add(weight.mul(maker)?)?;
        if include_risk {
            self.risk = risk(self.risk, other.risk)?;
            self.loss_touch = risk(self.loss_touch, other.loss_touch)?;
        }
        self.approximated_mass = self.approximated_mass.add(weight.mul(other.approximated_mass)?)?;
        self.transition_error_unresolved |= other.transition_error_unresolved;
        self.maker_bound_unresolved |= frozen_maker.is_none() && other.maker_bound_unresolved;
        self.latest_flat_time = self.latest_flat_time
            .zip(other.latest_flat_time)
            .map(|(left, right)| left.max(right));
        Ok(())
    }
}

struct Node {
    depth: usize,
    review_cut: bool,
    value: Evaluation,
    risk_uses_prefix_only: bool,
    predecessors: Vec<(usize, Interval, Option<Interval>)>,
    graph_index: usize,
}

impl Node {
    fn new(policy: &WindowPolicy<'_>, depth: usize, review_cut: bool, graph_index: usize) -> Self {
        Self {
            depth,
            review_cut,
            graph_index,
            value: Evaluation::zero(policy),
            risk_uses_prefix_only: false,
            predecessors: Vec::new(),
        }
    }

    fn add_successor(
        &mut self,
        value: &Evaluation,
        probability: Interval,
        frozen_maker: Option<Interval>,
    ) -> Result<()> {
        self.value.add_weighted(value, probability, !self.risk_uses_prefix_only, frozen_maker)
    }
}

/// Wealth is terminal marked wealth or an enclosed wait value. At a resource
/// cut it stays a diagnostic mark, and the open probability is accounted for.
fn leaf(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
    settled: bool,
    flat_gain: Option<Interval>,
    capture_maker_at_end: bool,
) -> Result<Evaluation> {
    let mut value = Evaluation::zero(policy);
    let operating = state.time < policy.business_end();
    let projection = if operating || capture_maker_at_end {
        RewardProjection::Both
    } else {
        RewardProjection::Wealth
    };
    let (wealth, maker) = represented_rewards(state.branches.iter(), projection)?;
    value.wealth = wealth.add(flat_gain.unwrap_or(Interval::point(0.0)))?;
    value.maker_notional = maker;
    value.maker_bound_unresolved = operating && flat_gain.is_none();
    value.latest_flat_time = (settled || flat_gain.is_some()).then_some(state.time);
    if !settled && flat_gain.is_none() {
        value.approximated_mass = Interval::point(1.0);
    }
    // A flat wait with constant wealth and an isolated margin law preserves
    // the financial resources. Unknown prefix history remains unknown.
    let closes_risk = settled || flat_gain == Some(Interval::point(0.0))
        && continuation_bound::flat_resources_invariant(&policy.runtime.law);
    let risk = continuation_bound::represented_boundary_risks(
        &policy.runtime.law,
        state,
        closes_risk,
        [PathRiskEvent::HardInvariantBreach, PathRiskEvent::MaximumLossTouch],
    )?;
    value.risk = risk.map(|[breach, _]| breach);
    value.loss_touch = risk.map(|[_, loss]| loss);
    Ok(value)
}

fn certified_closure(
    exit: &JointExitPolicy<'_>,
    state: &JointPosterior,
    business_end: f64,
) -> Result<(bool, Option<Interval>)> {
    if state.time < business_end {
        Ok((false, continuation_bound::flat_wait_wealth(exit, state)?))
    } else {
        Ok((exit.resolved(state)?, None))
    }
}

/// Share values of closed outcomes and selected reference actions at the
/// exact same posterior. Transition rows carry full successor posteriors and
/// are rebuilt within the receiving candidate's own expansion budget.
#[derive(Default)]
pub(super) struct SharedContinuations {
    values: BTreeMap<(String, bool), (Evaluation, qvi::ContinuationBoundary)>,
    references: BTreeMap<String, ReferenceAction>,
}

struct ReferenceAction {
    id: String,
    flow: bool,
    review: f64,
    closed: Option<ClosedContinuation>,
}

impl SharedContinuations {
    fn reference(
        &mut self,
        policy: &WindowPolicy<'_>,
        state: &JointPosterior,
        posterior_sha256: &str,
    ) -> Result<Continuation> {
        if let Some(reference) = self.references.get(posterior_sha256) {
            let (row, _) = policy.paired_row(
                state, &reference.id, reference.flow, false, reference.review,
            )?;
            return Ok(Continuation {
                action: reference.id.clone(),
                total: mass(&row)?,
                row,
                closed: reference.closed.clone(),
            });
        }
        let (selected, flow, review) = baseline(policy, state)?;
        if self.references.len() < policy.contract.options.maximum_states {
            self.references.insert(posterior_sha256.to_owned(), ReferenceAction {
                id: selected.action.clone(),
                flow,
                review,
                closed: selected.closed.clone(),
            });
        }
        Ok(selected)
    }

    fn closed_outcome(
        &mut self,
        policy: &WindowPolicy<'_>,
        exit: &JointExitPolicy<'_>,
        state: &JointPosterior,
        fingerprint: &str,
        capture_maker_at_end: bool,
    ) -> Result<Option<(Evaluation, qvi::ContinuationBoundary)>> {
        let key = (fingerprint.to_owned(), capture_maker_at_end);
        if let Some(value) = self.values.get(&key) {
            return Ok(Some(value.clone()));
        }
        let (settled, gain) = certified_closure(exit, state, policy.business_end())?;
        let boundary = if settled {
            Some(qvi::ContinuationBoundary::Settled)
        } else {
            gain.map(|wealth_increment| qvi::ContinuationBoundary::FlatWait { wealth_increment })
        };
        let Some(boundary) = boundary else {
            return Ok(None);
        };
        let terminal = (leaf(policy, state, settled, gain, capture_maker_at_end)?, boundary);
        if self.values.len() < policy.contract.options.maximum_states {
            self.values.insert(key, terminal.clone());
        }
        Ok(Some(terminal))
    }
}

fn graph_node(
    state: &JointPosterior,
    at_ns: u64,
    posterior_sha256: String,
    value: &Evaluation,
) -> qvi::ContinuationNode {
    qvi::ContinuationNode {
        posterior_sha256,
        model_time: state.time,
        at_ns,
        action: None,
        boundary: None,
        first_arrival_law: None,
        first_arrival_projection: None,
        value: value.snapshot(),
        predecessors: Vec::new(),
        successors: Vec::new(),
    }
}

/// Build the selected observable graph within the released expansion budgets,
/// then back up its value vector. Directly valued leaves use no expansion slots.
pub(super) fn evaluate(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
    now_ns: u64,
    root_posterior_sha256: &str,
    action: &str,
    first: qvi::SparseAction<JointPosterior>,
    shared: &mut SharedContinuations,
) -> Result<EvaluatedContinuation> {
    let business_end = policy.business_end();
    let exit = policy.exit();
    let options = &policy.contract.options;
    let mut nodes = vec![Node::new(policy, 0, false, 0)];
    let mut graph = qvi::ModeledContinuation {
        nodes: vec![graph_node(state, now_ns, root_posterior_sha256.to_owned(), &nodes[0].value)],
    };
    let mut successors = BTreeMap::<(usize, bool, String), usize>::new();
    let mut pending = vec![(0, state.clone())];
    let mut first = Some(first);
    while let Some((index, state)) = pending.pop() {
        qvi::check_decision_cancellation()?;
        let depth = nodes[index].depth;
        let graph_index = nodes[index].graph_index;
        let time = state.time;
        let operating = time < business_end;
        let settled = index == 0 && !operating && exit.resolved(&state)?;
        let disposal_cut = !operating
            && (time >= policy.contract.dispose_until || depth >= options.maximum_depth);
        if settled || nodes[index].review_cut || disposal_cut {
            nodes[index].value = leaf(policy, &state, settled, None, false)?;
            graph.nodes[graph_index].boundary = Some(if settled {
                qvi::ContinuationBoundary::Settled
            } else if nodes[index].review_cut {
                qvi::ContinuationBoundary::ReviewCut
            } else {
                qvi::ContinuationBoundary::DisposalCut
            });
            continue;
        }

        let last_review = index > 0 && operating
            && (depth >= options.maximum_depth || nodes.len() >= options.maximum_states);
        let continuation = match first.take() {
            Some(row) => mass(&row).map(|total| Continuation {
                action: action.to_owned(), row, total, closed: None,
            }),
            None if operating => shared.reference(
                policy, &state, &graph.nodes[graph_index].posterior_sha256,
            ),
            None => policy.modeled_disposal_row(&state)
                .and_then(|(action, row)| mass(&row).map(|total| Continuation {
                    action, row, total, closed: None,
                })),
        };
        let Continuation { action, row, total, closed } = match continuation {
            Ok(continuation) => continuation,
            Err(reason) if qvi::outside_value_support(&reason) || qvi::compute_deadline(&reason) => {
                qvi::check_decision_cancellation()?;
                nodes[index].value = leaf(policy, &state, false, None, false)?;
                graph.nodes[graph_index].boundary = Some(qvi::ContinuationBoundary::Unavailable { reason });
                continue;
            }
            Err(reason) => return Err(reason),
        };
        graph.nodes[graph_index].action = Some(action);
        graph.nodes[graph_index].first_arrival_law = Some(row.first_arrival_law);
        graph.nodes[graph_index].first_arrival_projection = row.projection;
        let unresolved_transition = !row.first_arrival_law.numerically_exact();
        nodes[index].value.transition_error_unresolved = unresolved_transition;
        nodes[index].value.maker_bound_unresolved = operating && unresolved_transition;
        if unresolved_transition {
            // Only the input's absorbing risk prefix is certified by this row.
            let risks = continuation_bound::represented_boundary_risks(
                &policy.runtime.law, &state, false,
                [PathRiskEvent::HardInvariantBreach, PathRiskEvent::MaximumLossTouch],
            )?;
            nodes[index].risk_uses_prefix_only = true;
            nodes[index].value.risk = risks.map(|[breach, _]| breach);
            nodes[index].value.loss_touch = risks.map(|[_, loss]| loss);
        }
        let mut closed = closed;
        let mut outcomes = row.outcomes;
        outcomes.retain(|outcome| outcome.probability > 0.0);
        outcomes.sort_by(|a, b| b.probability.total_cmp(&a.probability));
        let next_depth = depth.checked_add(1).ok_or("continuation depth overflow")?;
        let first_pending = pending.len();
        let mut open_outcomes = 0;
        for outcome in outcomes {
            qvi::check_decision_cancellation()?;
            let state = outcome.state;
            if state.time <= time {
                return Err("wealth reference failed to advance".into());
            }
            let probability = Interval::point(outcome.probability).div_positive(total)?;
            let at_ns = policy.artifact.model_deadline_ns(state.time)?;
            let capture_maker_at_end = operating && state.time >= business_end;
            let fingerprint = controller::fingerprint(&state)?;
            let terminal = match closed.take() {
                Some(ClosedContinuation { value, boundary }) => Some((value, boundary)),
                None => shared.closed_outcome(
                    policy, &exit, &state, &fingerprint, capture_maker_at_end,
                )?,
            };
            let child_graph;
            let mut frozen_maker_notional = None;
            if let Some((value, boundary)) = terminal {
                if capture_maker_at_end {
                    frozen_maker_notional = Some(value.maker_notional);
                }
                let mut child = graph_node(&state, at_ns, fingerprint, &value);
                child.boundary = Some(boundary);
                child_graph = graph.nodes.len();
                graph.nodes.push(child);
                nodes[index].add_successor(&value, probability, None)?;
            } else {
                let can_expand = open_outcomes < options.maximum_outcomes;
                open_outcomes += 1;
                let key = (next_depth, last_review, fingerprint.clone());
                let child = if can_expand {
                    match successors.get(&key).copied() {
                        Some(child) => Some((child, false)),
                        None if nodes.len() < options.maximum_states => {
                            let child = nodes.len();
                            let graph_slot = graph.nodes.len();
                            let node = Node::new(policy, next_depth, last_review, graph_slot);
                            graph.nodes.push(graph_node(&state, at_ns, fingerprint.clone(), &node.value));
                            nodes.push(node);
                            successors.insert(key, child);
                            Some((child, true))
                        }
                        None => None,
                    }
                } else {
                    None
                };
                if let Some((child, unexpanded)) = child {
                    child_graph = nodes[child].graph_index;
                    if capture_maker_at_end {
                        // Freeze Maker at T while disposal keeps changing wealth and risk.
                        let (_, frozen_maker) = represented_rewards(
                            state.branches.iter(), RewardProjection::MakerNotional,
                        )?;
                        frozen_maker_notional = Some(frozen_maker);
                    }
                    nodes[child].predecessors.push((index, probability, frozen_maker_notional));
                    if unexpanded {
                        pending.push((child, state));
                    }
                } else {
                    let value = leaf(policy, &state, false, None, capture_maker_at_end)?;
                    if capture_maker_at_end {
                        frozen_maker_notional = Some(value.maker_notional);
                    }
                    let mut child = graph_node(&state, at_ns, fingerprint, &value);
                    child.boundary = Some(qvi::ContinuationBoundary::ResourceCut);
                    child_graph = graph.nodes.len();
                    graph.nodes.push(child);
                    nodes[index].add_successor(&value, probability, None)?;
                }
            }
            graph.nodes[child_graph].predecessors.push(graph_index);
            graph.nodes[graph_index].successors.push(qvi::ContinuationEdge {
                observation: outcome.observation,
                probability,
                duration: outcome.duration,
                integration_start: outcome.integration_start,
                frozen_maker_notional,
                successor: child_graph,
            });
        }
        graph.nodes[graph_index].check_successor_observations(&graph.nodes, policy.runtime.law.fifo.as_ref())?;
        pending[first_pending..].reverse();
    }

    // Depth is in the shared-state key, so the graph is acyclic.
    let mut backup: Vec<_> = (1..nodes.len()).collect();
    backup.sort_unstable_by_key(|&child| (std::cmp::Reverse(nodes[child].depth), child));
    for child in backup {
        qvi::check_decision_cancellation()?;
        let graph_index = nodes[child].graph_index;
        graph.nodes[graph_index].value = nodes[child].value.snapshot();
        let child = std::mem::replace(&mut nodes[child], Node::new(policy, 0, false, graph_index));
        for (parent, probability, frozen_maker) in child.predecessors {
            nodes[parent].add_successor(&child.value, probability, frozen_maker)?;
        }
    }
    let mut result = nodes.swap_remove(0).value;
    if state.time >= business_end {
        let (_, frozen_maker) =
            represented_rewards(state.branches.iter(), RewardProjection::MakerNotional)?;
        result.maker_notional = frozen_maker;
    }
    for probability in [&mut result.risk, &mut result.loss_touch].into_iter().flatten() {
        probability.lower = probability.lower.max(0.0);
        probability.upper = probability.upper.min(1.0);
        probability.validate()?;
    }
    result.maker_notional.lower = result.maker_notional.lower.max(0.0);
    result.maker_notional.validate()?;
    graph.nodes[0].value = result.snapshot();
    let sha256 = graph.fingerprint()?;
    Ok(EvaluatedContinuation { value: result, graph: std::sync::Arc::new(graph), sha256 })
}
