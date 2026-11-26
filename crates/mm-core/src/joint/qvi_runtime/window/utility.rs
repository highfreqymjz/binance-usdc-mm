use super::*;
use crate::joint::wealth::{CapitalUtility, represented_wealth};

pub(super) struct Capital<'a> {
    pub utility: &'a CapitalUtility,
    pub equity: Interval,
    pub decimals: u8,
}

impl Capital<'_> {
    pub fn value(&self, state: &JointPosterior) -> Result<Interval> {
        self.utility.expected(self.equity, state, self.decimals)
    }

    fn inventory_value(
        &self,
        policy: &WindowPolicy<'_>,
        state: &JointPosterior,
    ) -> Result<Interval> {
        policy.kernel().validate_state(state.time, state)?;
        self.value(state)
    }
}

pub(super) struct Evaluation {
    pub value: Interval,
    pub wealth: Interval,
    pub at_terminal: Interval,
    pub risk: Option<Interval>,
    pub approximated_mass: Interval,
    pub omitted_transition_mass: bool,
}

fn midpoint(value: Interval) -> f64 {
    0.5 * value.lower + 0.5 * value.upper
}

fn mass(row: &qvi::SparseAction<JointPosterior>) -> Result<Interval> {
    let mut total = Interval::point(0.0);
    for outcome in &row.outcomes {
        if !outcome.probability.is_finite() || outcome.probability < 0.0 {
            return Err("invalid utility transition mass".into());
        }
        total = total.add(Interval::point(outcome.probability))?;
    }
    if total.lower > 1.0 + 1e-10 || total.upper < 1.0 - 1e-10 {
        return Err("incomplete utility transition".into());
    }
    Ok(total)
}

/// Select a reference using the observation shared by all physical branches.
/// Compare one review of each supported protective policy at marked equity.
fn baseline(
    policy: &WindowPolicy<'_>,
    capital: &Capital<'_>,
    state: &JointPosterior,
) -> Result<(Interval, qvi::SparseAction<JointPosterior>)> {
    let remaining = policy.business_end() - state.time;
    let mut best = None;
    for id in policy.paired_menu(state, false)? {
        qvi::check_decision_deadline()?;
        let row = match policy.paired_action(state.time, remaining, state, false, &id) {
            Ok(row) => row,
            Err(reason) if qvi::outside_value_support(&reason) => continue,
            Err(reason) => return Err(reason),
        };
        let mut score = Interval::point(0.0);
        let total = mass(&row)?;
        for outcome in &row.outcomes {
            score = score.add(
                Interval::point(outcome.probability)
                    .mul(capital.inventory_value(policy, &outcome.state)?)?,
            )?;
        }
        let score = score.div_positive(total)?;
        if best
            .as_ref()
            .is_none_or(|(incumbent, _)| midpoint(score) > midpoint(*incumbent))
        {
            best = Some((score, row));
        }
    }
    best.ok_or_else(|| qvi::OUTSIDE_SUPPORT.into())
}

/// Propagate only the selected observable policy. All observation outcomes
/// enter the expectation. A resource cut cannot turn a missing tail into a
/// terminal liquidation, nor silently discard a losing path.
pub(super) fn evaluate(
    policy: &WindowPolicy<'_>,
    capital: &Capital<'_>,
    state: &JointPosterior,
    first: Option<qvi::SparseAction<JointPosterior>>,
) -> Result<Evaluation> {
    let zero = Interval::point(0.0);
    let mut result = Evaluation {
        value: zero,
        wealth: zero,
        at_terminal: zero,
        risk: policy.runtime.law.path_risk.as_ref().map(|_| zero),
        approximated_mass: zero,
        omitted_transition_mass: false,
    };
    let mut pending = vec![(state.clone(), Interval::point(1.0), first, 0usize)];
    let mut states = 1usize;
    let options = &policy.contract.options;
    while let Some((state, weight, first, depth)) = pending.pop() {
        qvi::check_decision_deadline()?;
        let time = state.time;
        let at_end = time >= policy.contract.dispose_until;
        let resolved = time >= policy.business_end() && policy.exit().resolved(&state)?;
        let flat = first.is_none()
            && time < policy.business_end()
            && continuation_bound::paired_flat_leaf(&policy.exit(), &state)?.is_some();
        let wealth = represented_wealth(state.branches.iter())?;
        if flat || time == policy.business_end() {
            result.at_terminal = result.at_terminal.add(weight.mul(wealth)?)?;
        }
        if flat || resolved || at_end {
            if at_end && !resolved && policy.contract.tail.is_some() {
                return Err("utility outside support: unresolved disposal tail".into());
            }
            result.value = result.value.add(weight.mul(capital.value(&state)?)?)?;
            result.wealth = result.wealth.add(weight.mul(wealth)?)?;
            if let Some(acc) = result.risk {
                result.risk =
                    continuation_bound::inventory_path_risk(&policy.runtime.law, &state, resolved)?
                        .map(|v| acc.add(weight.mul(v)?))
                        .transpose()?;
            }
            continue;
        }
        if first.is_none()
            && time < policy.business_end()
            && (depth >= options.maximum_depth
                || states >= options.maximum_states
                || time >= policy.end)
        {
            let (continuation, _) = baseline(policy, capital, &state)?;
            result.value = result.value.add(weight.mul(continuation)?)?;
            result.approximated_mass = result.approximated_mass.add(weight)?;
            if result.risk.is_some() {
                // The unexpanded suffix carries unknown path-risk mass. Keep a
                // conservative enclosure instead of dropping the certificate.
                result.risk = Some(Interval { lower: 0.0, upper: 1.0 });
            }
            continue;
        }
        if depth >= options.maximum_depth {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let row = match first {
            Some(row) => row,
            None if time >= policy.business_end() => {
                policy.modeled_disposal_row(time, policy.contract.dispose_until - time, &state)?
            }
            None => baseline(policy, capital, &state)?.1,
        };
        let total = mass(&row)?;
        result.omitted_transition_mass |= row
            .first_arrival_numerical_error
            .is_some_and(|error| error > 0.0);
        // Outcomes stream into the expectation by probability mass: the
        // heaviest `maximum_outcomes` are expanded, every other one enters
        // at its own capital value and is accounted as approximated mass
        // (the same account as a depth cut), never dropped and never a
        // refusal of the whole row. In the disposal phase, where a resource
        // cut cannot stand in for the liquidation, the state budget still
        // refuses.
        let mut outcomes: Vec<_> = row
            .outcomes
            .into_iter()
            .filter(|outcome| outcome.probability != 0.0)
            .collect();
        if outcomes.iter().any(|outcome| outcome.state.time <= time) {
            return Err("utility reference failed to advance".into());
        }
        outcomes.sort_by(|a, b| b.probability.total_cmp(&a.probability));
        let expanded = outcomes.len().min(options.maximum_outcomes);
        states = states.saturating_add(expanded);
        if states > options.maximum_states && time >= policy.business_end() {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        let folded = outcomes.split_off(expanded);
        if !folded.is_empty() && time >= policy.business_end() {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        for outcome in folded {
            qvi::check_decision_deadline()?;
            let probability = weight.mul(Interval::point(outcome.probability).div_positive(total)?)?;
            result.value = result.value.add(probability.mul(capital.value(&outcome.state)?)?)?;
            result.wealth = result
                .wealth
                .add(probability.mul(represented_wealth(outcome.state.branches.iter())?)?)?;
            result.approximated_mass = result.approximated_mass.add(probability)?;
            if result.risk.is_some() {
                result.risk = Some(Interval { lower: 0.0, upper: 1.0 });
            }
        }
        for outcome in outcomes {
            let probability = Interval::point(outcome.probability).div_positive(total)?;
            pending.push((outcome.state, weight.mul(probability)?, None, depth + 1));
        }
    }
    Ok(result)
}
