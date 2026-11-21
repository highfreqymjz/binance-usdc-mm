//! Continuation at a numerical cut on the fixed T/g clock.
//!
//! A cut is not an economic stopping time. Before T the same finite
//! controlled generator encloses every modeled flow policy through g. At
//! or after T the same fixed disposal law supplies the absorption value.
//! A value enclosure carries no path-risk or live execution certificate.
use super::{
    EngineState, JointExitPolicy, JointPosterior, SparseInformationModel, qvi, residual, window,
};
use crate::Result;
use crate::engine::CommandStatus;
use crate::joint::belief_qvi::{Affine, FlowSpec, enclosure::FieldEnclosure};
use qvi::cell_enclosure::Interval;

/// Enclose both the represented model endpoint and the absolute mandate T.
pub(super) fn remaining_seconds(artifact: &super::Artifact, time: f64) -> Result<Interval> {
    if artifact.model_time(artifact.expires_ns)? != artifact.joint.options.end {
        return Err("continuation clock differs from absolute mandate T".into());
    }
    let offset = artifact
        .expires_ns
        .checked_sub(artifact.time_origin_ns)
        .ok_or("authorization T precedes the model origin")?;
    let exact_end =
        Interval::point(offset as f64).div_positive(Interval::point(1_000_000_000.0))?;
    let horizon = Interval {
        lower: exact_end.lower.min(artifact.joint.options.end),
        upper: exact_end.upper.max(artifact.joint.options.end),
    }
    // Covers a numerical cut at exactly `time` as well as a receipt whose
    // integer offset rounded to `time` when converted to model seconds.
    .sub(Interval {
        lower: time.next_down().max(0.0),
        upper: time.next_up(),
    })?;
    let seconds = Interval {
        lower: horizon.lower.max(0.0),
        upper: horizon.upper,
    };
    seconds.validate()?;
    Ok(seconds)
}

pub(super) fn leaf(
    policy: &JointExitPolicy<'_>,
    time: f64,
    state: &JointPosterior,
) -> Result<Option<qvi::SparseTerminal>> {
    policy.validate_state(time, state)?;
    let artifact = policy.artifact;
    let interval = if time < artifact.joint.options.end {
        match residual::operating_continuation(artifact, time, state) {
            Ok(Some(envelope)) => Some(envelope),
            Ok(None) => flat_flow_envelope(policy, state, PolicyClass::All, None)?.map(|v| v.value),
            Err(reason) if qvi::compute_deadline(&reason) => {
                // The structural bound does not enumerate the finite graph.
                // Preserve the deadline when this independent proof also fails.
                Some(
                    flat_flow_envelope(policy, state, PolicyClass::All, None)?
                        .ok_or(reason)?
                        .value,
                )
            }
            Err(reason) => return Err(reason),
        }
    } else if policy.resolved(state)? {
        return Ok(Some(policy.terminal(time, state)?));
    } else if policy.contract.tail.is_some() {
        policy.finite_disposal_value(state)?
    } else {
        None
    };
    Ok(interval.and_then(|bound| window::enclosed_leaf(bound.lower, bound.upper)))
}

/// Check the authoritative side of a command-free policy closure. A flat
/// modeled posterior alone cannot rule out Core protection and venue sweeps.
pub(super) fn core_has_no_exit_targets(core: &EngineState, now_ns: u64) -> bool {
    let Ok(health) = core.reconciled(now_ns) else {
        return false;
    };
    core.position_confirmed
        && core.ledger.position == 0
        && now_ns < health.private_valid_until_ns
        && core
            .venue_sweep
            .algo_checked_ns
            .is_some_and(|t| health.observed_ns <= t && t <= now_ns)
        && core.venue_sweep.open_algo_orders == Some(0)
        && core.orders.values().all(|order| order.order.terminal)
        && core.commands.values().all(|intent| {
            matches!(
                intent.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        })
}

#[derive(Clone, Copy)]
enum PolicyClass {
    All,
    NoNewRisk,
}

pub(super) struct FlatFlowEnvelope {
    pub(super) value: Interval,
    /// Every reachable mode is command-free and every held flow remains
    /// defined after any observation, even before the scheduler can react.
    pub(super) covers_live_wait: bool,
    uses_filtered_measure: bool,
    pub(super) wealth_is_pathwise_constant: bool,
}

pub(super) fn flat_evidence(envelope: Option<&FlatFlowEnvelope>) -> &'static str {
    match envelope {
        Some(bound) if bound.uses_filtered_measure => {
            "flat value bound applies uniformly to the complete conditioned FSP support; no nominal posterior weights or historical wealth enter the bound"
        }
        Some(_) => "flat value bound uses the exact-operator support route",
        None => "flat value bound is unknown",
    }
}

pub(super) fn flat_policy_bounds(
    policy: &JointExitPolicy<'_>,
    core: &EngineState,
    state: &JointPosterior,
    now_ns: u64,
) -> Result<Option<FlatFlowEnvelope>> {
    if !core_has_no_exit_targets(core, now_ns) {
        return Ok(None);
    }
    policy.validate_state(state.time, state)?;
    if core.check_joint_support_for_control().is_ok() {
        return flat_flow_envelope(policy, state, PolicyClass::NoNewRisk, None);
    }
    let Some(record) = &core.continuous_likelihood else {
        return Ok(None);
    };
    let error = &record.operator_error;
    let Some(proof) = &error.filtered_fsp else {
        return Ok(None);
    };
    // The retained measure, not the nominal mixture, establishes which
    // physical states must satisfy the continuation inequalities.
    if record.time != state.time
        || error.kernel_version.as_deref() != Some(policy.kernel.version()?.as_str())
        || proof.continuation_anchor.as_deref()
            != Some(super::controller::fingerprint(state)?.as_str())
        || proof.omitted_weight.upper != 0.0
    {
        return Ok(None);
    }
    error.validate()?;
    let retained = proof
        .retained
        .iter()
        .filter(|cell| cell.mass.upper > 0.0)
        .cloned()
        .map(|cell| cell.into_branch(1.0, state.time))
        .collect::<Vec<_>>();
    if retained.is_empty() {
        return Ok(None);
    }
    let mut support = state.clone();
    // Only a support witness. Its dummy masses must not enter a moment.
    support.branches = retained.into();
    flat_flow_envelope(policy, state, PolicyClass::NoNewRisk, Some(&support))
}

/// Compensate only ordinary intensity rows. Enabled-mark guards may thin a
/// row to zero; a scheduled receipt instead uses a categorical mass and must
/// never be multiplied by an intensity. A zero wealth leg needs no rate cap.
fn flow_reward_rate(
    flow: &FlowSpec,
    hidden: usize,
    points: &[Interval],
    axes: &[usize],
) -> Result<Option<Interval>> {
    // Every coordinate is unbounded. The common kernel enclosure knows which
    // expressions have a global range and refuses all other dependencies.
    let global = |field: &Affine| -> Result<Option<Interval>> {
        Ok(match field.enclose_with_unbounded_axes(points, axes)? {
            FieldEnclosure::Known(value) => Some(value),
            FieldEnclosure::Unknown(_) => None,
        })
    };
    let zero = Interval::point(0.0);
    let Some(mut row) = global(&flow.wealth_rate[hidden])? else {
        return Ok(None);
    };
    let mut add = |rate: &Affine, wealth: &Affine, guarded: bool| -> Result<bool> {
        let reward = global(wealth)?;
        if reward == Some(zero) {
            return Ok(true);
        }
        let Some(rate) = global(rate)? else {
            return Ok(false);
        };
        if rate == zero {
            return Ok(true);
        }
        let Some(reward) = reward else {
            return Ok(false);
        };
        if rate.lower < 0.0 {
            return Ok(false);
        }
        let mut leg = rate.mul(reward)?;
        if guarded {
            leg.lower = leg.lower.min(0.0);
            leg.upper = leg.upper.max(0.0);
        }
        row = row.add(leg)?;
        Ok(true)
    };
    for (j, rate) in flow.hidden_rates[hidden].iter().enumerate() {
        if j != hidden && !add(rate, &flow.hidden_wealth[hidden][j], false)? {
            return Ok(None);
        }
    }
    for mark in &flow.observations {
        for (rate, wealth) in mark.kernel[hidden].iter().zip(&mark.wealth[hidden]) {
            if !add(rate, wealth, true)? {
                return Ok(None);
            }
        }
    }
    if let Some(schedule) = &flow.scheduled {
        for mark in &schedule.observations {
            for wealth in &mark.wealth[hidden] {
                if global(wealth)? != Some(zero) {
                    return Ok(None);
                }
            }
        }
    }
    Ok(Some(row))
}

/// Bounded compensators of wealth-bearing transitions on an invariant flat
/// component. Integrating the extrema covers adaptive, observation-dependent
/// flow changes through fixed T. This is an expectation bound, not path risk.
fn flat_flow_envelope(
    policy: &JointExitPolicy<'_>,
    state: &JointPosterior,
    class: PolicyClass,
    filtered_support: Option<&JointPosterior>,
) -> Result<Option<FlatFlowEnvelope>> {
    if !policy.resolved(state)? {
        return Ok(None);
    }
    if let Some(support) = filtered_support
        && !policy.resolved(support)?
    {
        return Ok(None);
    }
    let kernel = &policy.kernel;
    let flows = |mode: usize| {
        kernel.model.modes[mode]
            .flows
            .iter()
            .map(|f| f.id.as_str())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let axes: Vec<_> = (0..state.known_coordinates.len()).collect();
    let points = vec![Interval::point(0.0); axes.len()];
    let root_flows = flows(state.known_mode);
    let mut covers_live_wait = root_flows.contains(policy.artifact.baseline_action.as_str());
    // Include a stopped/no-accrual interval conservatively.
    let mut rates = Interval::point(0.0);
    let mut bounded_rewards = true;
    let mut wealth_is_pathwise_constant = true;
    let mut work = vec![state.known_mode];
    work.extend(state.branches.iter().map(|branch| branch.state.mode));
    if matches!(class, PolicyClass::NoNewRisk) {
        // Reconciliation can rebind the known execution catalog mode without
        // a modeled physical jump. Include every possible flat catalog mode
        // when claiming a bound for the actual Core feedback class.
        for mode in 0..kernel.model.modes.len() {
            if policy.flat_mode(mode)? {
                work.push(mode);
            }
        }
    }
    let mut visited = std::collections::BTreeSet::new();
    while let Some(mode) = work.pop() {
        if !visited.insert(mode) {
            continue;
        }
        if !policy.flat_mode(mode)? || visited.len() > policy.artifact.joint.options.maximum_states
        {
            return Ok(None);
        }
        let spec = kernel.model.modes.get(mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
        // Core's Cancel and Reduce cannot create a new position while flat.
        // The only other intervention kinds are Post and Amend. Their plans
        // add risk and are outside this policy class. Reject any released
        // intervention lacking this classification or its concrete commands.
        // The current rooted selector rejects every risk-adding candidate;
        // its finite fast path admits command-free flows only. All modeled
        // interventions on this component must be concrete risk-adding plans
        // (checked below), so future admitted reoptimizations stay in this
        // safe flow closure even when the release also contains Maker menus.
        // The online policy version binds this selection rule to the bound.
        covers_live_wait &= flows(mode) == root_flows;
        for action in &spec.interventions {
            if matches!(class, PolicyClass::All)
                || !matches!(
                    policy.artifact.adds_risk_offline(mode, &action.id),
                    Ok(true)
                )
            {
                return Ok(None);
            }
        }
        // With no live or pending order, a physical sweep has no own fill or
        // command completion. This also rules out fills arriving after T.
        if kernel
            .law
            .events_of(mode)
            .any(|(_, event)| !event.fill_legs.is_empty() || event.completion.is_some())
        {
            return Ok(None);
        }
        for flow in &spec.flows {
            wealth_is_pathwise_constant &= pathwise_zero_wealth(flow, &points, &axes)?;
            for hidden in 0..kernel.model.hidden_states {
                if let Some(row) = flow_reward_rate(flow, hidden, &points, &axes)? {
                    rates.lower = rates.lower.min(row.lower);
                    rates.upper = rates.upper.max(row.upper);
                } else {
                    bounded_rewards = false;
                }
            }
            for event in flow.observations.iter().chain(
                flow.scheduled
                    .iter()
                    .flat_map(|schedule| &schedule.observations),
            ) {
                work.push(event.reset.mode);
            }
        }
    }
    // Mark wealth has a zero physical inventory coefficient. At T the same
    // disposal rule stops immediately because there is no physical claim.
    let seconds = remaining_seconds(policy.artifact, state.time)?;
    let value = if bounded_rewards {
        // Reward-free events also require global existence. Both value
        // branches check the complete flow closure through the fixed T.
        if !kernel.nonexplosive_flow_closure(state, &visited)? {
            return Ok(None);
        }
        if let Some(support) = filtered_support
            && !kernel.nonexplosive_flow_closure(support, &visited)?
        {
            return Ok(None);
        }
        // Every physical state satisfies the same bounds on future
        // incremental rewards. Any normalized posterior mixture preserves
        // the bounds, regardless of weight/density or past wealth error.
        rates.mul(seconds)?
    } else {
        if filtered_support.is_some() {
            return Ok(None); // The quadratic bound uses nominal moments.
        }
        let Some(value) = kernel.quadratic_flow_wealth_bound(state, &visited, seconds)? else {
            return Ok(None);
        };
        value
    };
    Ok(Some(FlatFlowEnvelope {
        value,
        covers_live_wait,
        uses_filtered_measure: filtered_support.is_some(),
        wealth_is_pathwise_constant,
    }))
}

/// Zero expected drift alone cannot establish pathwise wealth invariance.
/// Check every continuous and jump reward separately over all coordinates.
fn pathwise_zero_wealth(flow: &FlowSpec, points: &[Interval], axes: &[usize]) -> Result<bool> {
    let rewards = flow
        .wealth_rate
        .iter()
        .chain(flow.hidden_wealth.iter().flatten())
        .chain(
            flow.observations
                .iter()
                .flat_map(|mark| mark.wealth.iter().flatten()),
        )
        .chain(
            flow.scheduled
                .iter()
                .flat_map(|schedule| &schedule.observations)
                .flat_map(|mark| mark.wealth.iter().flatten()),
        );
    for reward in rewards {
        if !matches!(reward.enclose_with_unbounded_axes(points, axes)?,
            FieldEnclosure::Known(value) if value == Interval::point(0.0))
        {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Full-horizon union of all physical mandate breaches for the actual
/// command-free feedback class. Its flow menu, reconciliation modes, stopped
/// accrual and terminal policy are the same ones used by the live value bound.
/// This requires invariant physical resources, independently of expected PnL.
/// Unknown history cannot acquire a clear prefix from a flat account snapshot.
pub(super) fn flat_path_risk_bound(
    policy: &JointExitPolicy<'_>,
    core: &EngineState,
    state: &JointPosterior,
    now_ns: u64,
) -> Result<Option<Interval>> {
    use crate::risk::PathRiskStatus;
    if !core_has_no_exit_targets(core, now_ns) {
        return Ok(None);
    }
    let Some(contract) = &policy.kernel.law.path_risk else {
        return Ok(None);
    };
    // With q = 0 and no financial leg, the isolated margin buffer is
    // constant, as are wealth, zero holding age and accumulated exposure.
    if contract.isolated_margin.is_none() {
        return Ok(None);
    }
    let branch_risk = |branch: &super::super::belief_qvi::JointBranch| -> Result<Option<Interval>> {
        let Some(risk) = &branch.path_risk else {
            return Ok(None);
        };
        risk.validate(contract)?;
        if risk.at_seconds != state.time || risk.quantity_atoms != 0 {
            return Ok(None);
        }
        Ok(match risk.status() {
            PathRiskStatus::Clear => Some(Interval::point(0.0)),
            PathRiskStatus::Hit => Some(Interval::point(1.0)),
            PathRiskStatus::Unknown => None,
        })
    };
    if core.check_joint_support_for_control().is_ok() {
        let Some(envelope) = flat_flow_envelope(policy, state, PolicyClass::NoNewRisk, None)?
        else {
            return Ok(None);
        };
        if !envelope.covers_live_wait || !envelope.wealth_is_pathwise_constant {
            return Ok(None);
        }
        let mut mass = Interval::point(0.0);
        let mut event = mass;
        for branch in &state.branches {
            if branch.mass == 0.0 {
                continue;
            }
            let Some(probability) = branch_risk(branch)? else {
                return Ok(None);
            };
            let weight = Interval::point(branch.mass);
            mass = mass.add(weight)?;
            event = event.add(weight.mul(probability)?)?;
        }
        if mass.lower <= 0.0 {
            return Ok(None);
        }
        let probability = event.div_positive(mass)?;
        let probability = Interval {
            lower: probability.lower.max(0.0),
            upper: probability.upper.min(1.0),
        };
        probability.validate()?;
        return Ok(Some(probability));
    }
    let Some(record) = &core.continuous_likelihood else {
        return Ok(None);
    };
    let error = &record.operator_error;
    let Some(proof) = &error.filtered_fsp else {
        return Ok(None);
    };
    if record.time != state.time
        || error.kernel_version.as_deref() != Some(policy.kernel.version()?.as_str())
        || proof.continuation_anchor.as_deref()
            != Some(super::controller::fingerprint(state)?.as_str())
    {
        return Ok(None);
    }
    error.validate()?;
    let mut support = state.clone();
    support.branches = proof
        .retained
        .iter()
        .filter(|cell| cell.mass.upper > 0.0)
        .cloned()
        .map(|cell| cell.into_branch(1.0, state.time))
        .collect::<Vec<_>>()
        .into();
    if support.branches.is_empty() {
        return Ok(None);
    }
    let Some(envelope) = flat_flow_envelope(policy, state, PolicyClass::NoNewRisk, Some(&support))?
    else {
        return Ok(None);
    };
    if !envelope.covers_live_wait || !envelope.wealth_is_pathwise_constant {
        return Ok(None);
    }
    // Omitted paths may have pending claims or nonflat resources. The
    // conditional integrator charges their entire mass once as possible hits.
    proof
        .conditional_path_risk_bound(|cell| branch_risk(&cell.clone().into_branch(1.0, state.time)))
}
