//! Read-only forecast at a frozen Core prefix, with the same FSM binding as the root QVI.
use super::*;
use crate::joint::belief_qvi::{JointOrderBinding, outcome::BundleOutcome};

#[derive(Debug, Serialize)]
pub struct ActionOrderForecast {
    pub sequence: u64,
    pub clock_ns: u64,
    pub action_id: String,
    pub source_mode: usize,
    pub horizon_ns: u64,
    pub value_hash: String,
    pub evidence_reference: Option<ActionEvidenceSummary>,
    /// Commands whose local attempt at the decision cut is a forecast assumption.
    pub assumed_attempts: Vec<crate::joint::belief_qvi::JointCommandIdentity>,
    pub outcome: BundleOutcome,
}

pub struct ActionEvaluation {
    /// Released root review. An earlier visible event can reopen the decision.
    pub review_seconds: f64,
    pub plan: Plan,
    pub withdrawn_commands: Vec<crate::joint::belief_qvi::JointCommandIdentity>,
    /// Commands waiting on dependencies after the local dispatch prefix.
    pub held_commands: Vec<crate::joint::belief_qvi::JointCommandIdentity>,
    pub forecast: Result<ActionOrderForecast>,
    pub continuation: Result<crate::joint::wealth::ForecastEndpointValue>,
}

/// Released single-command alternatives for the observed execution mode. Binding,
/// geometry, request and confirmed-inventory checks run on each actual prefix.
/// The baseline keeps the existing orders; bundles remain available by explicit ID.
pub fn economic_action_menu(
    core: &EngineState,
) -> Result<std::collections::BTreeMap<&'static str, Vec<&str>>> {
    use crate::joint::parametric::TemplateAction;
    let artifact = core.continuous.as_ref().ok_or("active release absent")?;
    let mode = core
        .continuous_joint
        .as_ref()
        .ok_or("decision posterior absent")?
        .known_mode;
    let spec = artifact
        .model
        .modes
        .get(mode)
        .ok_or("decision mode outside release")?;
    let mut menu = std::collections::BTreeMap::from([
        ("keep", vec![artifact.baseline_action.as_str()]),
        ("post", Vec::new()),
        ("cancel", Vec::new()),
        ("reduce", Vec::new()),
    ]);
    if let Some(execution) = &artifact.execution {
        let interventions: std::collections::BTreeSet<_> =
            spec.interventions.iter().map(|a| a.id.as_str()).collect();
        for template in execution
            .templates
            .iter()
            .filter(|t| t.mode == mode && interventions.contains(t.action_id.as_str()))
        {
            let [command] = template.commands.as_slice() else {
                continue;
            };
            let group = match command.action {
                TemplateAction::Post { .. } => "post",
                TemplateAction::Reduce { .. } => "reduce",
                TemplateAction::Cancel { .. } => "cancel",
                TemplateAction::Amend { .. } => continue,
            };
            menu.get_mut(group)
                .unwrap()
                .push(template.action_id.as_str());
        }
    }
    Ok(menu)
}

/// Forecast each affected generation under a single specified action. Commands in
/// the immediately dispatchable prefix are conditioned on a local attempt now.
/// The physical activation, queue priority, fills and receipt clocks remain random.
pub fn forecast_order_action(
    core: &EngineState,
    action: &str,
    horizon_ns: u64,
) -> Result<ActionEvaluation> {
    use crate::engine::CommandStatus;
    let artifact = core.continuous.as_ref().ok_or("active release absent")?;
    if core.model_fault.is_some() || core.model_unavailable.is_some() {
        return Err("forecast model unavailable at this Core cut".into());
    }
    let prior = core
        .continuous_joint
        .as_ref()
        .ok_or("decision posterior absent")?;
    let information = core
        .continuous_state
        .as_ref()
        .ok_or("decision state absent")?;
    if horizon_ns == 0
        || prior.time != artifact.model_time(core.clock_ns)?
        || core
            .clock_ns
            .checked_add(horizon_ns)
            .is_none_or(|t| t > artifact.expires_ns)
    {
        return Err("order forecast outside the decision or mandate clock".into());
    }
    let accounting = window::server_accounting_time_range(core, core.clock_ns);
    let mut root = artifact.rooted_execution_posterior(core, prior, accounting)?;
    root.branches.reset_accrued_wealth();
    if information.mode != root.known_mode {
        return Err("forecast action binding mode differs from joint posterior".into());
    }
    let physical_id = action;
    let plan = artifact.compile_action_plan(root.known_mode, physical_id, information, core)?;
    let binding = artifact.bind_valuation_plan(core, &root, physical_id, plan, core.clock_ns)?;
    let runtime = &artifact.joint;
    let flow = if binding.successor.is_some() {
        artifact.baseline_action.as_str()
    } else {
        physical_id
    };
    let reset = binding.successor.as_ref().unwrap_or(&root).clone();
    let mut withdrawn_commands = Vec::new();
    let reset = window::withdraw_unsent_maker(
        artifact,
        runtime,
        reset,
        |id| !root.known_commands.iter().any(|old| old.identity == *id),
        |id| withdrawn_commands.push(id.clone()),
    )?;
    let mut assumed_attempts = Vec::new();
    let successor = window::ready_attempts(artifact, runtime, reset, |id| {
        assumed_attempts.push(id.clone())
    })?;
    let held_commands: Vec<_> = successor
        .known_commands
        .iter()
        .zip(&runtime.law.catalog[successor.known_mode].commands)
        .filter(|(_, c)| c.status == CommandStatus::Waiting)
        .map(|(c, _)| c.identity.clone())
        .collect();
    let kernel = artifact.joint_kernel(&artifact.joint);
    let mut orders: Vec<JointOrderBinding> = Vec::new();
    for o in successor.known_order_keys.iter().flatten().chain(
        successor
            .known_commands
            .iter()
            .flat_map(|c| c.target.iter().chain(c.result.iter())),
    ) {
        if !orders.iter().any(|old| old.key == o.key) {
            orders.push(o.clone());
        }
    }
    let value_hash = artifact.value_hash()?;
    let window = &artifact.joint.rooted_window;
    let end = (root.time + window.seconds).min(artifact.joint.options.end);
    let review_seconds = kernel.review_duration(&root, end - root.time, flow)?;
    let mut continuation = window::account_anchor(core, core.clock_ns).and_then(|equity| artifact.forecast_policy_value(
        &value_hash,
        &artifact.current_joint_kernel_version()?,
        &successor,
        Some((flow, review_seconds)),
        Some((&core.config.mandate, equity, core.config.contract.money_decimals)),
    ));
    // The value graph starts on the represented posterior. Without a bound
    // on the filtering error, its interval cannot bound the true action Q.
    if let Ok(value) = &mut continuation
        && (core
            .continuous_likelihood
            .as_ref()
            .is_none_or(|r| r.time != prior.time)
            || core.check_exact_joint_support().is_err())
    {
        value.incremental_utility_bound = None;
        value.unsupported_reasons.push("value and risk describe the represented root posterior; filtering error not transported".into());
    }
    let outcome = if held_commands.is_empty() {
        kernel.bundle_outcome(
            &successor,
            &orders,
            flow,
            horizon_ns,
            artifact.joint.price_atoms_per_tick,
        )
    } else {
        Err(
            "open-loop order forecast needs the dispatch schedule after dependency resolution"
                .into(),
        )
    };
    let evidence_reference = artifact
        .action_evidence_summaries
        .iter()
        .find(|s| {
            s.mode == root.known_mode
                && s.action_id == action
                && s.valid_from_ns <= core.clock_ns
                && core.clock_ns < s.valid_until_ns
        })
        .cloned();
    let forecast = outcome.and_then(|mut outcome| {
        let reset = successor.known_coordinates[outcome.mark_axis]
            - prior.known_coordinates[outcome.mark_axis];
        for prediction in &mut outcome.predictions {
            if let Some(change) = prediction.conditional_price_change_ticks.as_mut() {
                *change += reset;
                if !change.is_finite() {
                    return Err("nonfinite decision-relative mark change".into());
                }
            }
        }
        Ok(ActionOrderForecast {
            sequence: core.sequence,
            clock_ns: core.clock_ns,
            source_mode: root.known_mode,
            action_id: action.into(),
            horizon_ns,
            value_hash,
            evidence_reference,
            assumed_attempts,
            outcome,
        })
    });
    Ok(ActionEvaluation {
        review_seconds,
        plan: binding.plan,
        held_commands,
        withdrawn_commands,
        forecast,
        continuation,
    })
}
