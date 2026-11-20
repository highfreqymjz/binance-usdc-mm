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
use crate::joint::belief_qvi::Affine;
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
        match residual::operating_continuation(artifact, time, state)? {
            Some(envelope) => Some(envelope),
            None => flat_flow_envelope(policy, state, PolicyClass::All)?,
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
pub(super) fn core_has_no_exit_targets(core: &EngineState) -> bool {
    core.position_confirmed
        && core.ledger.position == 0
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

pub(super) fn flat_safe_upper(
    policy: &JointExitPolicy<'_>,
    core: &EngineState,
    state: &JointPosterior,
) -> Result<Option<f64>> {
    if !core_has_no_exit_targets(core) {
        return Ok(None);
    }
    policy.validate_state(state.time, state)?;
    Ok(flat_flow_envelope(policy, state, PolicyClass::NoNewRisk)?.map(|v| v.upper))
}

/// On this invariant component no event transfers wealth and g has no claim
/// to dispose of. Integrate the extrema of the running reward across all
/// reachable modes, hidden states and flows. This is a pathwise inequality;
/// conditioning, continuous diffusion and adaptive reviews require no mesh.
/// A pre-T unrestricted cut may NOT omit a reachable risk-adding impulse.
fn flat_flow_envelope(
    policy: &JointExitPolicy<'_>,
    state: &JointPosterior,
    class: PolicyClass,
) -> Result<Option<Interval>> {
    if !policy.resolved(state)? {
        return Ok(None);
    }
    let kernel = &policy.kernel;
    let constant = |field: &Affine| {
        field.nonlinear.is_empty()
            && field.coefficients.iter().all(|&x| x == 0.0)
            && field.intercept.is_finite()
    };
    let zero = |field: &Affine| constant(field) && field.intercept == 0.0;
    // Include a stopped/no-accrual interval conservatively.
    let mut rates = Interval::point(0.0);
    let mut work = vec![state.known_mode];
    work.extend(state.branches.iter().map(|branch| branch.state.mode));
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
        for action in &spec.interventions {
            if matches!(class, PolicyClass::All)
                || !matches!(policy.artifact.action_command_counts(mode, &action.id), Ok((_, n)) if n > 0)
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
            if !flow.hidden_wealth.iter().flatten().all(zero) {
                return Ok(None);
            }
            for field in &flow.wealth_rate {
                if !constant(field) {
                    return Ok(None);
                }
                rates.lower = rates.lower.min(field.intercept);
                rates.upper = rates.upper.max(field.intercept);
            }
            for event in flow.observations.iter().chain(
                flow.scheduled
                    .iter()
                    .flat_map(|schedule| &schedule.observations),
            ) {
                if !event.wealth.iter().flatten().all(zero) {
                    return Ok(None);
                }
                work.push(event.reset.mode);
            }
        }
    }
    // Mark wealth has a zero physical inventory coefficient. At T the same
    // disposal rule stops immediately because there is no physical claim.
    Ok(Some(
        rates.mul(remaining_seconds(policy.artifact, state.time)?)?,
    ))
}
