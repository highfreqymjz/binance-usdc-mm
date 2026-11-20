//! Continuation at a numerical cut on the fixed T/g clock.
//!
//! A cut is not an economic stopping time. Before T the same finite
//! controlled generator encloses every modeled flow policy through g. At
//! or after T the same fixed disposal law supplies the absorption value.
//! A value enclosure carries no path-risk or live execution certificate.
use super::{JointExitPolicy, JointPosterior, SparseInformationModel, qvi, residual, window};
use crate::Result;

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
