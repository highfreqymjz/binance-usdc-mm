//! Continuation at a numerical cut on the fixed T/g clock.
//!
//! A cut is not an economic stopping time. Before T, a flat envelope can
//! bound the command-free continuation. At or after T the fixed disposal
//! law supplies the absorption value.
//! A value enclosure carries no path-risk or live execution certificate.
use super::{EngineState, JointExitPolicy, JointPosterior, qvi};
use crate::Result;
use crate::engine::CommandStatus;
use crate::joint::belief_qvi::{FlowSpec, enclosure::FieldEnclosure};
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
    let nanos = crate::risk::integer_interval(i128::from(offset));
    let exact_end = Interval { lower: nanos.lower, upper: nanos.upper }
        .div_positive(Interval::point(1_000_000_000.0))?;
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
        && !core.has_unsettled_terminal_reports()
        && core.commands.values().all(|intent| {
            matches!(
                intent.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        })
}

/// Enclose the pathwise wealth increment for a command-free wait through T.
/// The released closure must have zero jump wealth and bounded running wealth.
pub(super) fn flat_wait_wealth(
    policy: &JointExitPolicy<'_>,
    state: &JointPosterior,
) -> Result<Option<Interval>> {
    if !policy.resolved(state)? {
        return Ok(None);
    }
    let kernel = &policy.kernel;
    let local;
    let coefficients = if std::ptr::eq(kernel.law, &policy.artifact.joint.law)
        && std::ptr::eq(kernel.model, &policy.artifact.model)
    {
        match policy.artifact.flat_wait_cache.get_or_init(|| {
            if matches!(policy.artifact.validation_cache.get(), Some(Ok(())))
                && let Some(released) = &policy.artifact.flat_wait_certificate
            {
                return Ok(Some(released.clone()));
            }
            flat_coefficients(policy)
        }) {
            Ok(Some(coefficients)) => coefficients,
            Ok(None) => return Ok(None),
            Err(reason) => return Err(reason.clone()),
        }
    } else {
        local = flat_coefficients(policy)?;
        let Some(coefficients) = &local else { return Ok(None) };
        coefficients
    };
    let visited = &coefficients.modes;
    if state.known_coordinates.len() != kernel.model.dimension
        || !super::JointKernel::nonexplosive_at(Some(state), visited, &coefficients.growth_axes)
    {
        return Ok(None);
    }
    // Mark wealth has a zero physical inventory coefficient. At T the same
    // disposal rule stops immediately because there is no physical claim.
    let seconds = remaining_seconds(policy.artifact, state.time)?;
    coefficients.wealth_rate.mul(seconds).map(Some)
}

impl super::Artifact {
    pub(crate) fn compile_flat_continuation(&self) -> Result<Option<super::FlatWaitCertificate>> {
        let Some(contract) = self.joint.exit.as_ref() else { return Ok(None) };
        flat_coefficients(&JointExitPolicy { artifact: self, contract, kernel: self.joint_kernel(&self.joint) })
    }
}

fn flat_coefficients(policy: &JointExitPolicy<'_>) -> Result<Option<super::FlatWaitCertificate>> {
    let kernel = &policy.kernel;
    let flows = |mode: usize| {
        kernel.model.modes[mode]
            .flows
            .iter()
            .map(|f| f.id.as_str())
            .collect::<std::collections::BTreeSet<_>>()
    };
    let axes: Vec<_> = (0..kernel.model.dimension).collect();
    let points = vec![Interval::point(0.0); axes.len()];

    // Include a stopped/no-accrual interval conservatively.
    let mut rates = Interval::point(0.0);
    let mut work = Vec::new();
    // Reconciliation can rebind the known catalog mode without a modeled
    // physical jump, so include all flat modes in the command-free scope.
    for mode in 0..kernel.model.modes.len() {
        if policy.flat_mode(mode)? {
            work.push(mode);
        }
    }
    let Some(first) = work.first() else { return Ok(None) };
    let root_flows = flows(*first);
    if !root_flows.contains(policy.artifact.baseline_action.as_str()) {
        return Ok(None);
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
        // Every intervention on this flat component must add risk so the
        // no-new-risk continuation stays in the flow closure.
        if flows(mode) != root_flows {
            return Ok(None);
        }
        for action in &spec.interventions {
            if !matches!(policy.artifact.adds_risk_offline(mode, &action.id), Ok(true))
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
            if !pathwise_zero_jump_wealth(flow, &points, &axes)? {
                return Ok(None);
            }
            for field in &flow.wealth_rate {
                let FieldEnclosure::Known(rate) = field.enclose_with_unbounded_axes(&points, &axes)? else {
                    return Ok(None);
                };
                rates.lower = rates.lower.min(rate.lower);
                rates.upper = rates.upper.max(rate.upper);
            }
            for event in &flow.observations {
                work.push(event.reset.mode);
            }
        }
    }
    let Some(growth_axes) = kernel.compile_nonexplosive_axes(&visited)? else {
        return Ok(None);
    };
    Ok(Some(super::FlatWaitCertificate {
        modes: visited,
        wealth_rate: rates,
        growth_axes,
    }))
}

/// With no jump rewards the global drift enclosure integrates pathwise.
fn pathwise_zero_jump_wealth(flow: &FlowSpec, points: &[Interval], axes: &[usize]) -> Result<bool> {
    let rewards = flow
        .hidden_wealth.iter().flatten()
        .chain(
            flow.observations
                .iter()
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
    if core.check_exact_joint_support().is_ok() {
        if flat_wait_wealth(policy, state)? != Some(Interval::point(0.0)) {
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
    Ok(None)
}

/// Bound already incurred physical breaches at the causal posterior. A
/// positive lower bound survives every subsequent policy. A clear prefix
/// supplies no bound on the future and cannot qualify a Maker action.
pub(super) fn verified_prefix_path_risk(
    kernel: &super::JointKernel<'_>,
    state: &JointPosterior,
    record: &crate::engine::LikelihoodRecord,
    kernel_version: &str,
) -> Result<Option<Interval>> {
    if kernel.law.path_risk.is_none() || record.time != state.time {
        return Ok(None);
    }
    let Some(budget) = record.operator_error.control_value_budget(
        kernel_version, record.support_projection,
    )? else {
        return Ok(None);
    };
    represented_boundary_risks(kernel.law, state, true, [None])?
        .map(|[risk]| budget.transport_probability(risk))
        .transpose()
}

/// Project absorbing indicators using the same represented atoms and mass.
/// An unexpanded suffix can still hit every boundary that is clear so far.
pub(super) fn represented_boundary_risks<const N: usize>(
    law: &super::super::belief_qvi::JointLaw,
    state: &JointPosterior,
    prefix_only: bool,
    boundaries: [Option<crate::risk::PathRiskBoundary>; N],
) -> Result<Option<[Interval; N]>> {
    use crate::risk::PathRiskStatus;
    let Some(contract) = &law.path_risk else {
        return Ok(None);
    };
    let mut mass = Interval::point(0.0);
    let mut hits = [mass; N];
    for branch in &state.branches {
        if let Some(risk) = &branch.path_risk {
            risk.validate(contract)?;
            if risk.at_seconds != state.time || risk.quantity_atoms != branch.physical_quantity(law)?
            {
                return Ok(None);
            }
        }
        let weight = Interval::point(branch.mass);
        mass = mass.add(weight)?;
        for (hit, boundary) in hits.iter_mut().zip(boundaries) {
            let status = branch.path_risk.as_ref()
                .map_or(PathRiskStatus::Unknown, |risk| risk.status_for(boundary));
            let event = match status {
                PathRiskStatus::Hit => Interval::point(1.0),
                PathRiskStatus::Clear if prefix_only => Interval::point(0.0),
                _ => Interval {
                    lower: 0.0,
                    upper: 1.0,
                },
            };
            *hit = hit.add(weight.mul(event)?)?;
        }
    }
    for hit in &mut hits {
        let p = hit.div_positive(mass)?;
        *hit = Interval {
            lower: p.lower.max(0.0),
            upper: p.upper.min(1.0),
        };
    }
    Ok(Some(hits))
}
