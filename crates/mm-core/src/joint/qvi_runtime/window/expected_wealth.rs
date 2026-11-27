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

/// Propagate only the selected observable policy. All observation outcomes
/// enter the expectation. A resource cut cannot turn a missing tail into a
/// terminal liquidation, nor silently discard a losing path.
pub(super) fn evaluate(
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
    first: qvi::SparseAction<JointPosterior>,
) -> Result<Evaluation> {
    let zero = Interval::point(0.0);
    let business_end = policy.business_end();
    let mut result = Evaluation {
        wealth: zero,
        maker_notional: if state.time >= business_end {
            represented_maker_notional(state)?
        } else {
            zero
        },
        risk: policy.runtime.law.path_risk.as_ref().map(|_| zero),
        loss_touch: policy.runtime.law.path_risk.as_ref().map(|_| zero),
        approximated_mass: zero,
        transition_error_unresolved: false,
        maker_bound_unresolved: false,
    };
    let mut pending = vec![(state.clone(), Interval::point(1.0), Some(first), 0usize, false)];
    let mut states = 1usize;
    let options = &policy.contract.options;
    while let Some((state, weight, first, depth, last_review)) = pending.pop() {
        qvi::check_decision_cancellation()?;
        let time = state.time;
        let operating = time < business_end;
        let resolved = !operating && policy.exit().resolved(&state)?;
        let flat_gain = if first.is_none() && operating {
            continuation_bound::flat_wait_wealth(&policy.exit(), &state)?
        } else {
            None
        };
        let disposal_cut = !operating
            && (time >= policy.contract.dispose_until || depth >= options.maximum_depth);
        if flat_gain.is_some() || resolved || last_review || disposal_cut {
            let wealth = represented_wealth(state.branches.iter())?.add(flat_gain.unwrap_or(zero))?;
            result.wealth = result.wealth.add(weight.mul(wealth)?)?;
            if operating {
                result.maker_notional = result.maker_notional
                    .add(weight.mul(represented_maker_notional(&state)?)?)?;
            }
            if flat_gain.is_none() && !resolved {
                result.approximated_mass = result.approximated_mass.add(weight)?;
                result.maker_bound_unresolved |= operating;
            }
            accumulate_path_risk(&mut result, policy, &state, weight, resolved)?;
            continue;
        }
        // The root window limits the first review. The reference continues
        // toward the authorization end while its continuation budget permits.
        let final_baseline_review = first.is_none() && operating
            && (depth >= options.maximum_depth || states >= options.maximum_states);
        if depth >= options.maximum_depth && !final_baseline_review {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let continuation = match first {
            Some(row) => Ok(row),
            None if operating => baseline(policy, &state),
            None => policy.modeled_disposal_row(
                time,
                policy.contract.dispose_until - time,
                &state,
            ),
        };
        let row = match continuation {
            Ok(row) => row,
            Err(reason) if qvi::outside_value_support(&reason) || qvi::compute_deadline(&reason) => {
                qvi::check_decision_cancellation()?;
                let wealth = represented_wealth(state.branches.iter())?;
                result.wealth = result.wealth.add(weight.mul(wealth)?)?;
                result.approximated_mass = result.approximated_mass.add(weight)?;
                if operating {
                    result.maker_notional = result.maker_notional
                        .add(weight.mul(represented_maker_notional(&state)?)?)?;
                    result.maker_bound_unresolved = true;
                }
                accumulate_path_risk(&mut result, policy, &state, weight, false)?;
                continue;
            }
            Err(reason) => return Err(reason),
        };
        let total = mass(&row)?;
        let unresolved_transition = row.first_arrival_numerical_error != Some(0.0);
        result.transition_error_unresolved |= unresolved_transition;
        result.maker_bound_unresolved |= operating && unresolved_transition;
        // Outcomes stream into the expectation by probability mass: the
        // heaviest `maximum_outcomes` are expanded, every other one enters
        // at its current marked wealth and is accounted as approximated mass
        // (the same account as a depth cut), never dropped and never a
        // refusal of the whole row. An unresolved disposal tail still
        // prevents a profit enclosure.
        let mut outcomes = row.outcomes;
        outcomes.retain(|outcome| outcome.probability != 0.0);
        if outcomes.iter().any(|outcome| outcome.state.time <= time) {
            return Err("wealth reference failed to advance".into());
        }
        outcomes.sort_by(|a, b| b.probability.total_cmp(&a.probability));
        let expanded = outcomes.len()
            .min(options.maximum_outcomes)
            .min(options.maximum_states.saturating_sub(states));
        states += expanded;
        for outcome in outcomes.drain(expanded..) {
            qvi::check_decision_cancellation()?;
            let probability = weight.mul(Interval::point(outcome.probability).div_positive(total)?)?;
            let before_business_end = outcome.state.time < business_end;
            let terminal = !before_business_end && policy.exit().resolved(&outcome.state)?;
            let flat_gain = if before_business_end {
                continuation_bound::flat_wait_wealth(&policy.exit(), &outcome.state)?
            } else {
                None
            };
            let wealth = represented_wealth(outcome.state.branches.iter())?
                .add(flat_gain.unwrap_or(zero))?;
            result.wealth = result.wealth.add(probability.mul(wealth)?)?;
            if operating {
                result.maker_notional = result.maker_notional
                    .add(probability.mul(represented_maker_notional(&outcome.state)?)?)?;
            }
            if !terminal && flat_gain.is_none() {
                result.approximated_mass = result.approximated_mass.add(probability)?;
                result.maker_bound_unresolved |= outcome.state.time < business_end;
            }
            accumulate_path_risk(&mut result, policy, &outcome.state, probability, terminal)?;
        }
        for outcome in outcomes {
            let probability = Interval::point(outcome.probability).div_positive(total)?;
            let probability = weight.mul(probability)?;
            // Accumulate at T, before numerical errors in later disposal
            // rows can affect the Maker expectation.
            if operating && outcome.state.time >= business_end {
                result.maker_notional = result.maker_notional
                    .add(probability.mul(represented_maker_notional(&outcome.state)?)?)?;
            }
            pending.push((outcome.state, probability, None, depth.saturating_add(1), final_baseline_review));
        }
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

fn accumulate_path_risk(
    result: &mut Evaluation,
    policy: &WindowPolicy<'_>,
    state: &JointPosterior,
    weight: Interval,
    terminal: bool,
) -> Result<()> {
    let (Some(risk), Some(loss_touch)) = (result.risk, result.loss_touch) else {
        return Ok(());
    };
    if let Some([risk_probability, loss_probability]) = continuation_bound::represented_boundary_risks(
        &policy.runtime.law,
        state,
        terminal,
        [None, Some(crate::risk::PathRiskBoundary::MaximumLoss)],
    )? {
        result.risk = Some(risk.add(weight.mul(risk_probability)?)?);
        result.loss_touch = Some(loss_touch.add(weight.mul(loss_probability)?)?);
    } else {
        result.risk = None;
        result.loss_touch = None;
    }
    Ok(())
}
