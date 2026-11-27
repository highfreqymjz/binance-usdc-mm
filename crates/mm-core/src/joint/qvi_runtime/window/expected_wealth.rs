use super::*;
use crate::joint::wealth::represented_wealth;

pub(super) struct Evaluation {
    pub wealth: Interval,
    pub maker_notional: Interval,
    pub risk: Option<Interval>,
    pub loss_touch: Option<Interval>,
    pub approximated_mass: Interval,
    pub transition_error_unresolved: bool,
    maker_bound_unresolved: bool,
}

impl Evaluation {
    pub(super) fn has_value_bounds(&self) -> bool {
        self.approximated_mass.upper == 0.0 && !self.transition_error_unresolved
    }

    pub(super) fn maker_notional_bound(&self) -> Option<Interval> {
        (!self.maker_bound_unresolved).then_some(self.maker_notional)
    }
}

fn represented_maker_notional(state: &JointPosterior) -> Result<Interval> {
    let mut notional = Interval::point(0.0);
    let mut mass = Interval::point(0.0);
    for branch in &state.branches {
        let weight = Interval::point(branch.mass);
        let turnover = branch.maker_turnover.ok_or("Maker forecast accumulator absent")?;
        notional = notional.add(weight.mul(turnover.notional)?)?;
        mass = mass.add(weight)?;
    }
    let mut notional = notional.div_positive(mass)?;
    notional.lower = notional.lower.max(0.0);
    notional.validate()?;
    Ok(notional)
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

/// Select a reference from common observable information. A better protected
/// continuation can replace the incumbent only when its enclosed terminal
/// wealth, Maker notional and loss risk support that choice.
fn baseline(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
) -> Result<qvi::SparseAction<JointPosterior>> {
    struct ClosedValue {
        wealth: Interval,
        maker: Interval,
        loss: Interval,
    }

    let end = policy.business_end();
    let remaining = end - state.time;
    let mut best: Option<(Option<ClosedValue>, qvi::SparseAction<JointPosterior>)> = None;
    let zero = Interval::point(0.0);
    for id in policy.paired_menu(state, false)? {
        qvi::check_decision_cancellation()?;
        let row = match policy.paired_action(state.time, remaining, state, &id) {
            Ok(row) => row,
            Err(reason) if qvi::outside_value_support(&reason) => continue,
            Err(reason) => return Err(reason),
        };
        let total = mass(&row)?;
        for outcome in &row.outcomes {
            policy.kernel().validate_state(outcome.state.time, &outcome.state)?;
        }
        let closed = (|| -> Result<Option<ClosedValue>> {
            if row.first_arrival_numerical_error != Some(0.0) {
                return Ok(None);
            }
            let mut value = ClosedValue { wealth: zero, maker: zero, loss: zero };
            for outcome in &row.outcomes {
                if outcome.probability == 0.0 {
                    continue;
                }
                let state = &outcome.state;
                let settled = state.time >= end && policy.exit().resolved(state)?;
                let gain = if settled {
                    zero
                } else if state.time < end {
                    let Some(gain) = continuation_bound::flat_wait_wealth(&policy.exit(), state)? else {
                        return Ok(None);
                    };
                    gain
                } else {
                    return Ok(None);
                };
                let Some([loss]) = continuation_bound::represented_boundary_risks(
                    &policy.runtime.law,
                    state,
                    settled,
                    [Some(crate::risk::PathRiskBoundary::MaximumLoss)],
                )? else {
                    return Ok(None);
                };
                let weight = Interval::point(outcome.probability).div_positive(total)?;
                let wealth = represented_wealth(state.branches.iter())?.add(gain)?;
                value.wealth = value.wealth.add(weight.mul(wealth)?)?;
                value.maker = value.maker.add(weight.mul(represented_maker_notional(state)?)?)?;
                value.loss = value.loss.add(weight.mul(loss)?)?;
            }
            Ok(Some(value))
        })()?;
        let improve = best.as_ref().is_none_or(|(incumbent, _)| {
            closed.as_ref().zip(incumbent.as_ref()).is_some_and(|(value, old)| {
                value.wealth.lower >= old.wealth.upper
                    && value.loss.upper <= old.loss.lower
                    && (strictly_above(value.maker, old.maker)
                        || (value.maker.lower == value.maker.upper
                            && value.maker == old.maker
                            && strictly_above(value.wealth, old.wealth)))
            })
        });
        if improve {
            if closed.is_none() {
                return Ok(row);
            }
            best = Some((closed, row));
        }
    }
    best.map(|(_, row)| row).ok_or_else(|| qvi::OUTSIDE_SUPPORT.into())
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
        }
    }

    fn add_weighted(&mut self, other: &Self, weight: Interval) -> Result<()> {
        let risk = |value: Option<Interval>, other: Option<Interval>| {
            value.zip(other).map(|(value, other)| value.add(weight.mul(other)?)).transpose()
        };
        self.wealth = self.wealth.add(weight.mul(other.wealth)?)?;
        self.maker_notional = self.maker_notional.add(weight.mul(other.maker_notional)?)?;
        self.risk = risk(self.risk, other.risk)?;
        self.loss_touch = risk(self.loss_touch, other.loss_touch)?;
        self.approximated_mass = self.approximated_mass.add(weight.mul(other.approximated_mass)?)?;
        self.transition_error_unresolved |= other.transition_error_unresolved;
        self.maker_bound_unresolved |= other.maker_bound_unresolved;
        Ok(())
    }
}

struct Node {
    state: Option<JointPosterior>,
    depth: usize,
    review_cut: bool,
    value: Evaluation,
    predecessors: Vec<(usize, Interval)>,
}

impl Node {
    fn new(policy: &WindowPolicy<'_>, state: JointPosterior, depth: usize, review_cut: bool) -> Self {
        Self {
            state: Some(state),
            depth,
            review_cut,
            value: Evaluation::zero(policy),
            predecessors: Vec::new(),
        }
    }
}

/// Wealth is terminal marked wealth or an enclosed wait value. At a resource
/// cut it stays a diagnostic mark, and the open probability is accounted for.
fn leaf(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
    settled: bool,
    flat_gain: Option<Interval>,
) -> Result<Evaluation> {
    let mut value = Evaluation::zero(policy);
    value.wealth = represented_wealth(state.branches.iter())?
        .add(flat_gain.unwrap_or(Interval::point(0.0)))?;
    if state.time < policy.business_end() {
        value.maker_notional = represented_maker_notional(state)?;
        value.maker_bound_unresolved = flat_gain.is_none();
    }
    if !settled && flat_gain.is_none() {
        value.approximated_mass = Interval::point(1.0);
    }
    // The flat closure certifies wealth. Risk still needs a certified clear
    // history and a closure of all the physical resource bounds.
    let risk = continuation_bound::represented_boundary_risks(
        &policy.runtime.law,
        state,
        settled,
        [None, Some(crate::risk::PathRiskBoundary::MaximumLoss)],
    )?;
    value.risk = risk.map(|[breach, _]| breach);
    value.loss_touch = risk.map(|[_, loss]| loss);
    Ok(value)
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
    let options = &policy.contract.options;
    let mut nodes = vec![Node::new(policy, state.clone(), 0, false)];
    let mut successors = BTreeMap::new();
    let mut first = Some(first);
    let mut index = 0;
    while index < nodes.len() {
        qvi::check_decision_cancellation()?;
        let node = &mut nodes[index];
        let state = node.state.take().ok_or("missing unexpanded continuation state")?;
        let depth = node.depth;
        let time = state.time;
        let operating = time < business_end;
        let settled = !operating && policy.exit().resolved(&state)?;
        let flat_gain = if index > 0 && operating {
            continuation_bound::flat_wait_wealth(&policy.exit(), &state)?
        } else {
            None
        };
        let disposal_cut = !operating
            && (time >= policy.contract.dispose_until || depth >= options.maximum_depth);
        if flat_gain.is_some() || settled || node.review_cut || disposal_cut {
            node.value = leaf(policy, &state, settled, flat_gain)?;
            index += 1;
            continue;
        }

        let last_review = index > 0 && operating
            && (depth >= options.maximum_depth || nodes.len() >= options.maximum_states);
        let continuation = match first.take() {
            Some(row) => Ok(row),
            None if operating => baseline(policy, &state),
            None => policy.modeled_disposal_row(time, policy.contract.dispose_until - time, &state),
        };
        let row = match continuation {
            Ok(row) => row,
            Err(reason) if qvi::outside_value_support(&reason) || qvi::compute_deadline(&reason) => {
                qvi::check_decision_cancellation()?;
                nodes[index].value = leaf(policy, &state, false, None)?;
                index += 1;
                continue;
            }
            Err(reason) => return Err(reason),
        };
        let total = mass(&row)?;
        let unresolved_transition = row.first_arrival_numerical_error != Some(0.0);
        nodes[index].value.transition_error_unresolved = unresolved_transition;
        nodes[index].value.maker_bound_unresolved = operating && unresolved_transition;
        let mut outcomes = row.outcomes;
        outcomes.retain(|outcome| outcome.probability > 0.0);
        outcomes.sort_by(|a, b| b.probability.total_cmp(&a.probability));
        let next_depth = depth.checked_add(1).ok_or("continuation depth overflow")?;
        for (ordinal, outcome) in outcomes.into_iter().enumerate() {
            qvi::check_decision_cancellation()?;
            let state = outcome.state;
            if state.time <= time {
                return Err("wealth reference failed to advance".into());
            }
            let probability = Interval::point(outcome.probability).div_positive(total)?;
            if operating && state.time >= business_end {
                // Disposal changes wealth and risk. Maker notional is frozen at T.
                let maker = &mut nodes[index].value.maker_notional;
                *maker = maker.add(probability.mul(represented_maker_notional(&state)?)?)?;
            }

            if ordinal < options.maximum_outcomes {
                let key = (next_depth, last_review, controller::fingerprint(&state)?);
                let child = match successors.get(&key).copied() {
                    Some(child) => Some(child),
                    None if nodes.len() < options.maximum_states => {
                        let child = nodes.len();
                        successors.insert(key, child);
                        nodes.push(Node::new(policy, state.clone(), next_depth, last_review));
                        Some(child)
                    }
                    None => None,
                };
                if let Some(child) = child {
                    nodes[child].predecessors.push((index, probability));
                    continue;
                }
            }

            let settled = state.time >= business_end && policy.exit().resolved(&state)?;
            let flat_gain = if state.time < business_end {
                continuation_bound::flat_wait_wealth(&policy.exit(), &state)?
            } else {
                None
            };
            nodes[index].value.add_weighted(&leaf(policy, &state, settled, flat_gain)?, probability)?;
        }
        index += 1;
    }

    // States enter the work list in increasing depth. Every contribution to
    // a child has arrived before that child's vector is backed up.
    while nodes.len() > 1 {
        let child = nodes.pop().ok_or("missing expanded continuation state")?;
        for (parent, probability) in child.predecessors {
            nodes[parent].value.add_weighted(&child.value, probability)?;
        }
    }
    let mut result = nodes.pop().ok_or("missing continuation root")?.value;
    if state.time >= business_end {
        result.maker_notional = represented_maker_notional(state)?;
    }
    if result.transition_error_unresolved {
        result.risk = None;
        result.loss_touch = None;
    } else {
        for probability in [&mut result.risk, &mut result.loss_touch].into_iter().flatten() {
            probability.lower = probability.lower.max(0.0);
            probability.upper = probability.upper.min(1.0);
            probability.validate()?;
        }
    }
    result.maker_notional.lower = result.maker_notional.lower.max(0.0);
    result.maker_notional.validate()?;
    Ok(result)
}
