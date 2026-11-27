use super::*;
use crate::joint::wealth::{RewardProjection, represented_rewards};
use crate::risk::PathRiskEvent;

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

impl Evaluation {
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

enum Continuation {
    Open(qvi::SparseAction<JointPosterior>, Interval),
    Closed(Evaluation),
}

/// Select a reference from common observable information. A better protected
/// continuation can replace the incumbent only when its enclosed terminal
/// wealth, Maker notional and loss risk support that choice.
fn baseline(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
) -> Result<Continuation> {
    let end = policy.business_end();
    let time = state.time;
    let remaining = end - time;
    let exit = policy.exit();
    let mut best = None::<Evaluation>;
    for id in policy.paired_menu(state, false)? {
        qvi::check_decision_cancellation()?;
        let row = match policy.paired_action(time, remaining, state, &id) {
            Ok(row) => row,
            Err(reason) if qvi::outside_value_support(&reason) => continue,
            Err(reason) => return Err(reason),
        };
        let total = mass(&row)?;
        for outcome in &row.outcomes {
            exit.kernel.validate_state(outcome.state.time, &outcome.state)?;
        }
        let closed = (|| -> Result<Option<Evaluation>> {
            if !row.first_arrival_law.numerically_exact() {
                return Ok(None);
            }
            let mut value = Evaluation::zero(policy);
            for outcome in &row.outcomes {
                qvi::check_decision_cancellation()?;
                if outcome.probability == 0.0 {
                    continue;
                }
                let state = &outcome.state;
                if state.time <= time {
                    return Err("wealth reference failed to advance".into());
                }
                let (settled, gain) = certified_closure(&exit, state, end)?;
                if !settled && gain.is_none() {
                    return Ok(None);
                }
                let terminal = leaf(policy, state, settled, gain, true)?;
                if terminal.loss_touch.is_none() {
                    return Ok(None);
                }
                let weight = Interval::point(outcome.probability).div_positive(total)?;
                value.add_weighted(&terminal, weight, true)?;
            }
            Ok(Some(value))
        })()?;
        let improve = best.as_ref().is_none_or(|old| {
            closed.as_ref().is_some_and(|value| {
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
            let Some(closed) = closed else {
                return Ok(Continuation::Open(row, total));
            };
            best = Some(closed);
        }
    }
    best.map(Continuation::Closed).ok_or_else(|| qvi::OUTSIDE_SUPPORT.into())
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

    fn add_weighted(&mut self, other: &Self, weight: Interval, include_risk: bool) -> Result<()> {
        let risk = |value: Option<Interval>, other: Option<Interval>| {
            value.zip(other).map(|(value, other)| value.add(weight.mul(other)?)).transpose()
        };
        self.wealth = self.wealth.add(weight.mul(other.wealth)?)?;
        self.maker_notional = self.maker_notional.add(weight.mul(other.maker_notional)?)?;
        if include_risk {
            self.risk = risk(self.risk, other.risk)?;
            self.loss_touch = risk(self.loss_touch, other.loss_touch)?;
        }
        self.approximated_mass = self.approximated_mass.add(weight.mul(other.approximated_mass)?)?;
        self.transition_error_unresolved |= other.transition_error_unresolved;
        self.maker_bound_unresolved |= other.maker_bound_unresolved;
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
    predecessors: Vec<(usize, Interval)>,
}

impl Node {
    fn new(policy: &WindowPolicy<'_>, depth: usize, review_cut: bool) -> Self {
        Self {
            depth,
            review_cut,
            value: Evaluation::zero(policy),
            risk_uses_prefix_only: false,
            predecessors: Vec::new(),
        }
    }

    fn add_successor(&mut self, value: &Evaluation, probability: Interval) -> Result<()> {
        self.value.add_weighted(value, probability, !self.risk_uses_prefix_only)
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
    // The flat closure certifies wealth. Risk still needs a certified clear
    // history and a closure of all the physical resource bounds.
    let risk = continuation_bound::represented_boundary_risks(
        &policy.runtime.law,
        state,
        settled,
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

/// Build the supported observable graph within the released budgets, then
/// back up the value vector through the recorded predecessors. Complete
/// identical posteriors at the same depth share one expansion.
pub(super) fn evaluate(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
    first: qvi::SparseAction<JointPosterior>,
) -> Result<Evaluation> {
    let business_end = policy.business_end();
    let exit = policy.exit();
    let options = &policy.contract.options;
    let mut nodes = vec![Node::new(policy, 0, false)];
    let mut successors = BTreeMap::<(usize, bool, String), usize>::new();
    let mut pending = vec![(0, state.clone())];
    let mut first = Some(first);
    while let Some((index, state)) = pending.pop() {
        qvi::check_decision_cancellation()?;
        let node = &mut nodes[index];
        let depth = node.depth;
        let time = state.time;
        let operating = time < business_end;
        // Child states have already been checked for a certified closure.
        let settled = index == 0 && !operating && exit.resolved(&state)?;
        let disposal_cut = !operating
            && (time >= policy.contract.dispose_until || depth >= options.maximum_depth);
        if settled || node.review_cut || disposal_cut {
            node.value = leaf(policy, &state, settled, None, false)?;
            continue;
        }

        let last_review = index > 0 && operating
            && (depth >= options.maximum_depth || nodes.len() >= options.maximum_states);
        let continuation = match first.take() {
            Some(row) => {
                let total = mass(&row)?;
                Ok(Continuation::Open(row, total))
            }
            None if operating => baseline(policy, &state),
            None => policy.modeled_disposal_row(time, policy.contract.dispose_until - time, &state)
                .and_then(|row| mass(&row).map(|total| Continuation::Open(row, total))),
        };
        let (row, total) = match continuation {
            Ok(Continuation::Open(row, total)) => (row, total),
            Ok(Continuation::Closed(value)) => {
                nodes[index].value = value;
                continue;
            }
            Err(reason) if qvi::outside_value_support(&reason) || qvi::compute_deadline(&reason) => {
                qvi::check_decision_cancellation()?;
                nodes[index].value = leaf(policy, &state, false, None, false)?;
                continue;
            }
            Err(reason) => return Err(reason),
        };
        let unresolved_transition = !row.first_arrival_law.numerically_exact();
        nodes[index].value.transition_error_unresolved = unresolved_transition;
        nodes[index].value.maker_bound_unresolved = operating && unresolved_transition;
        if unresolved_transition {
            // This row's outcome weights cannot certify a suffix event.
            // A hit already present in its input posterior remains absorbing.
            let risks = continuation_bound::represented_boundary_risks(
                &policy.runtime.law,
                &state,
                false,
                [PathRiskEvent::HardInvariantBreach, PathRiskEvent::MaximumLossTouch],
            )?;
            nodes[index].risk_uses_prefix_only = true;
            nodes[index].value.risk = risks.map(|[breach, _]| breach);
            nodes[index].value.loss_touch = risks.map(|[_, loss]| loss);
        }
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
            let capture_maker_at_end = operating && state.time >= business_end;
            let (settled, flat_gain) = certified_closure(&exit, &state, business_end)?;
            if settled || flat_gain.is_some() {
                // A certified leaf contributes its own value without a
                // successor fingerprint or a slot in the expansion budget.
                let value = leaf(policy, &state, settled, flat_gain, capture_maker_at_end)?;
                nodes[index].add_successor(&value, probability)?;
                continue;
            }

            let can_expand = open_outcomes < options.maximum_outcomes;
            open_outcomes += 1;
            if can_expand {
                let key = (next_depth, last_review, controller::fingerprint(&state)?);
                let child = match successors.get(&key).copied() {
                    Some(child) => Some((child, false)),
                    None if nodes.len() < options.maximum_states => {
                        let child = nodes.len();
                        successors.insert(key, child);
                        nodes.push(Node::new(policy, next_depth, last_review));
                        Some((child, true))
                    }
                    None => None,
                };
                if let Some((child, unexpanded)) = child {
                    if capture_maker_at_end {
                        // Disposal changes wealth and risk. Maker notional is frozen at T.
                        let maker = &mut nodes[index].value.maker_notional;
                        let (_, frozen_maker) = represented_rewards(
                            state.branches.iter(),
                            RewardProjection::MakerNotional,
                        )?;
                        *maker = maker.add(probability.mul(frozen_maker)?)?;
                    }
                    nodes[child].predecessors.push((index, probability));
                    if unexpanded {
                        pending.push((child, state));
                    }
                    continue;
                }
            }

            let value = leaf(policy, &state, false, None, capture_maker_at_end)?;
            nodes[index].add_successor(&value, probability)?;
        }
        pending[first_pending..].reverse();
    }

    // Depth is part of the key. Backing up in descending depth sends the
    // complete successor vector exactly once to every incoming edge.
    let mut backup: Vec<_> = (1..nodes.len()).collect();
    backup.sort_unstable_by_key(|&child| (std::cmp::Reverse(nodes[child].depth), child));
    for child in backup {
        qvi::check_decision_cancellation()?;
        let child = std::mem::replace(&mut nodes[child], Node::new(policy, 0, false));
        for (parent, probability) in child.predecessors {
            nodes[parent].add_successor(&child.value, probability)?;
        }
    }
    nodes.truncate(1);
    let mut result = nodes.pop().ok_or("missing continuation root")?.value;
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
    Ok(result)
}
