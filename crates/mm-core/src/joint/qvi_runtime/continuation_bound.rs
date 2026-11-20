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

pub(super) fn leaf(
    policy: &JointExitPolicy<'_>,
    time: f64,
    state: &JointPosterior,
) -> Result<Option<qvi::SparseTerminal>> {
    policy.validate_state(time, state)?;
    let artifact = policy.artifact;
    let interval = if time < artifact.joint.options.end {
        residual::operating_continuation(artifact, time, state)?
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

/// Exact upper for the no-new-risk class on a verified flat component of K.
/// Neither continuous-price dynamics nor the posterior weights are needed:
/// every possible physical path in that component earns exactly zero.
/// Starting flat alone is insufficient. Verify reachable inventory, all
/// physical jumps, all running rewards and any still-outstanding claims.
pub(super) fn flat_safe_upper(
    policy: &JointExitPolicy<'_>,
    core: &EngineState,
    state: &JointPosterior,
) -> Result<Option<f64>> {
    if !core_has_no_exit_targets(core) || !policy.resolved(state)? {
        return Ok(None);
    }
    policy.validate_state(state.time, state)?;
    let kernel = &policy.kernel;
    let zero = |field: &Affine| {
        field.intercept == 0.0
            && field.nonlinear.is_empty()
            && field
                .coefficients
                .iter()
                .all(|&coefficient| coefficient == 0.0)
    };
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
            if !matches!(policy.artifact.action_command_counts(mode, &action.id), Ok((_, n)) if n > 0)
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
            if !flow
                .wealth_rate
                .iter()
                .chain(flow.hidden_wealth.iter().flatten())
                .all(zero)
            {
                return Ok(None);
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
    Ok(Some(0.0))
}
