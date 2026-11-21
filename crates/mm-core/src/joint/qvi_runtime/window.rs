//! Fixed-T Bellman window rooted at the live joint posterior (#107 item 1).
//!
//! A release seed graph cannot cover live prices, Hawkes memory, and resources.
//! On the closed command-free finite domain, compare the same-K stopped rows
//! with a residual envelope through the absolute T and fixed disposal g.
//! Outside this domain the diagnostic window starts at the live posterior and
//! ends at W = min(t + seconds, T). At W < T it requires a verified same-T/g
//! continuation at the cut. Ordinary new risk remains unqualified.
//!
//! The review plan δ is part of the action (final design §8.1, a = (u, δ)):
//! every wait flow is offered with δ = D / 2^k for k = 0, 1, ... while
//! δ >= `minimum_review_seconds` (D the release's maximum review), and the
//! Bellman maximum chooses among them. The next decision is the first of an
//! observation, δ and T. Review times off this set stay an explicit scope gap.
use super::*;

const REVIEW_TAG: &str = "@review:";
pub(super) const ONLINE_POLICY_VERSION: &str = "joint-online-fixed-T-residual-or-window-v39";

/// The release's review plans below the maximum D: D/2, D/4, ... >= minimum.
fn review_plans(maximum: f64, minimum: f64) -> Result<Vec<f64>> {
    if !maximum.is_finite() || !minimum.is_finite() || minimum <= 0.0 || minimum > maximum {
        return Err("invalid rooted window review range".into());
    }
    let mut plans = Vec::new();
    let mut review = maximum * 0.5;
    while review >= minimum {
        plans.push(review);
        review *= 0.5;
        if plans.len() > 64 {
            return Err("rooted window review range exceeds 64 halvings".into());
        }
    }
    Ok(plans)
}

/// A window action id: the kernel action and, for a wait flow with a review
/// plan shorter than the maximum, its halving index k >= 1.
fn split_review(id: &str) -> Result<(&str, Option<usize>)> {
    match id.split_once(REVIEW_TAG) {
        None => Ok((id, None)),
        Some((base, k)) => {
            let k: usize = k.parse().map_err(|_| "malformed review action id")?;
            if k == 0 {
                return Err("malformed review action id".into());
            }
            Ok((base, Some(k)))
        }
    }
}

struct WindowPolicy<'a> {
    artifact: &'a Artifact,
    runtime: &'a JointRuntime,
    contract: &'a JointExitContract,
    window: &'a RootedWindowContract,
    /// Business window end W (<= T).
    end: f64,
    scope: &'a ActionScope,
    root: ExitKey,
}

impl<'a> WindowPolicy<'a> {
    fn kernel(&self) -> JointKernel<'a> {
        self.artifact.joint_kernel(self.runtime)
    }
    fn exit(&self) -> JointExitPolicy<'a> {
        JointExitPolicy {
            kernel: self.kernel(),
            artifact: self.artifact,
            contract: self.contract,
        }
    }
    fn business_end(&self) -> f64 {
        self.runtime.options.end
    }
}

impl qvi::SparseInformationModel for WindowPolicy<'_> {
    type State = JointPosterior;
    fn version(&self) -> Result<String> {
        controller::fingerprint(&(
            "joint-rooted-window-v16",
            self.artifact.time_origin_ns,
            self.artifact.joint_kernel_version(self.runtime)?,
            self.contract,
            self.window.seconds.to_bits(),
            self.window.minimum_review_seconds.to_bits(),
            "shared-full-restricted-v2",
            self.end.to_bits(),
            self.scope.source_mode,
            &self.root,
            &self.scope.bindings,
            &self.scope.omissions,
        ))
    }
    fn state_key(&self, time: f64, state: &JointPosterior) -> Result<ExitKey> {
        self.kernel().state_key(time, state)
    }
    fn validate_state(&self, time: f64, state: &JointPosterior) -> Result<()> {
        self.kernel().validate_state(time, state)
    }
    fn intervention_rank(&self, state: &JointPosterior) -> Result<u64> {
        self.kernel().intervention_rank(state)
    }
    fn stopped(&self, time: f64, state: &JointPosterior) -> Result<bool> {
        Ok(time >= self.business_end() && self.exit().resolved(state)?)
    }
    fn terminal(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        if self.stopped(time, state)? {
            return self.exit().terminal(time, state);
        }
        if time >= self.contract.dispose_until {
            return qvi::SparseInformationModel::terminal(&self.exit(), time, state);
        }
        if time >= self.business_end() || time != self.end {
            return Err("rooted window terminal off its fixed window end".into());
        }
        self.budget_leaf(time, state)?.ok_or_else(|| {
            format!(
                "{}: fixed window cut has no verified continuation",
                qvi::COMPUTE_DEADLINE
            )
            .into()
        })
    }
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
    ) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        if time >= self.business_end() {
            return self.exit().actions(time, remaining, state);
        }
        let remaining = remaining.min(self.business_end() - time);
        let kernel = self.kernel();
        let mode = self
            .artifact
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        // A zero-time command reset can produce a different state at the
        // same clock. Only the exact root receives the actual Core plans.
        let at_root = time.to_bits() == self.root.0
            && state.known_mode == self.scope.source_mode
            && kernel.state_key(time, state)? == self.root;
        let reviews = review_plans(
            kernel.maximum_review_seconds,
            self.window.minimum_review_seconds,
        )?;
        let headroom = request_axis(self.artifact)
            .map(|axis| state.known_coordinates.get(axis).copied().ok_or(qvi::OUTSIDE_SUPPORT))
            .transpose()?;
        // Count the complete supported action domain before constructing any
        // potentially large joint outcome rows. Never return a partial menu.
        let short_reviews = reviews.iter().filter(|&&review| review < remaining).count();
        let mut groups = Vec::new();
        let mut count = 0usize;
        for (id, flow) in mode
            .flows
            .iter()
            .map(|flow| (flow.id.as_str(), true))
            .chain(
                mode.interventions
                    .iter()
                    .map(|action| (action.id.as_str(), false)),
            )
        {
            if at_root && !self.scope.supports(state.known_mode, id) {
                continue;
            }
            if !at_root && let Some(headroom) = headroom {
                let (risk, total) = self.artifact.action_command_counts(state.known_mode, id)?;
                if risk != 0 && total as f64 > headroom {
                    continue;
                }
            }
            if !kernel.supports_action(state, id)? {
                continue;
            }
            count = count.checked_add(if flow { 1 + short_reviews } else { 1 })
                .ok_or(qvi::COMPUTE_DEADLINE)?;
            if count > self.window.options.maximum_actions {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
            groups.push((id, flow));
        }
        let mut actions = Vec::with_capacity(count);
        for (id, flow) in groups {
            let action = if at_root && !flow {
                let next = self
                    .scope
                    .binding(state.known_mode, id)?
                    .successor
                    .as_ref()
                    .ok_or("root intervention lacks a bound Core successor")?;
                JointKernel::intervention_action(state, id, next.clone())
            } else {
                kernel.selected_action(time, remaining, state, id)?
            };
            if action.outcomes.len() > self.window.options.maximum_outcomes {
                return Err(qvi::COMPUTE_DEADLINE.into());
            }
            actions.push(action);
            if flow {
                for (index, review) in reviews.iter().enumerate() {
                    if *review >= remaining {
                        continue;
                    }
                    let mut variant =
                        kernel.selected_review(time, remaining, state, id, *review)?;
                    if variant.outcomes.len() > self.window.options.maximum_outcomes {
                        return Err(qvi::COMPUTE_DEADLINE.into());
                    }
                    variant.id = format!("{id}{REVIEW_TAG}{}", index + 1);
                    actions.push(variant);
                }
            }
        }
        // Future nodes use the released execution law, not the root's plan.
        // These are model-local choices; live Core support is rechecked at
        // the next real decision and is not proved by this graph.
        Ok(actions)
    }

    fn budget_leaf(
        &self,
        time: f64,
        state: &JointPosterior,
    ) -> Result<Option<qvi::SparseTerminal>> {
        super::continuation_bound::leaf(&self.exit(), time, state)
    }
    /// The no-new-risk policy on the same graph: before T every action that
    /// adds no risk; at and after T the fixed disposal g.
    fn restricted_allows(
        &self,
        time: f64,
        state: &JointPosterior,
        action: &str,
    ) -> Result<Option<bool>> {
        if time >= self.business_end() {
            return Ok(Some(true));
        }
        let (base, _) = split_review(action)?;
        Ok(Some(
            !self.artifact.adds_risk_offline(state.known_mode, base)?,
        ))
    }
}

pub(super) fn enclosed_leaf(lower: f64, upper: f64) -> Option<qvi::SparseTerminal> {
    if !lower.is_finite() || !upper.is_finite() || lower > upper {
        return None;
    }
    let value = 0.5 * lower + 0.5 * upper;
    let error = if lower == upper {
        0.0
    } else {
        (value - lower).max(upper - value).next_up()
    };
    error.is_finite().then_some(qvi::SparseTerminal {
        value: if lower == upper { lower } else { value },
        error: Some(error),
    })
}

/// Request axis: one scalar consumed by every command. Its unit is the
/// per-dimension maximum c̄ of the place/amend/cancel/reduce cost vectors,
/// and its start the ledger's admissible count of c̄ with the risk-increasing
/// reserve: any mix of n <= that many commands costs at most n · c̄ per
/// dimension, so it fits (#187). Conservative when kinds differ, and no
/// refill inside the window is assumed. The root actions themselves are
/// checked exactly below.
fn request_axis(artifact: &Artifact) -> Option<usize> {
    artifact.joint.law.request_headroom_axis
}

/// Coverage from decision through dispatch under this clock proof. The
/// driver's send-time reservation is still checked against fresh facts.
pub(super) fn server_accounting_time_range(
    state: &EngineState,
    now_ns: u64,
) -> Option<crate::request_budget::TimeRange> {
    const ENDPOINT: &str = "/fapi/v1/time";
    if state.authority_faults.contains_key(ENDPOINT) {
        return None;
    }
    state
        .authority_sources
        .get(ENDPOINT)?
        .request_accounting_range(now_ns)
}

/// Check the exact plan the proposal would carry against the current ledger,
/// in command order with each kind's cost vector and reserve treatment.
fn root_requests_admitted(
    plan: &Plan,
    requests: &crate::request_budget::ManagedRequests,
    time: crate::request_budget::TimeRange,
) -> bool {
    use super::super::control::Action;
    use crate::request_budget::Purpose;
    let mut commands = Vec::with_capacity(plan.commands.len());
    for command in &plan.commands {
        let (kind, purpose) = match command.action {
            Action::Post { .. } => ("place", Purpose::IncreaseRisk),
            Action::Amend { .. } => ("amend", Purpose::IncreaseRisk),
            Action::Cancel { .. } => ("cancel", Purpose::Safety),
            Action::Reduce { .. } => ("reduce", Purpose::Safety),
        };
        let Some(costs) = requests.command_costs.get(kind) else {
            return false;
        };
        commands.push((costs, purpose));
    }
    requests.budget.admits_sequence(&commands, time)
}
/// Evaluate the same semi-Markov objective using stopped generator rows on
/// the closed finite domain. There is no recursive time-window graph here.
#[allow(clippy::too_many_arguments)]
fn finite_decision(
    artifact: &Artifact,
    state: &EngineState,
    information: &qvi::State,
    posterior: &JointPosterior,
    scope: &ActionScope,
    proof: &residual::FiniteReoptimizationEnvelope,
    end: f64,
    now_ns: u64,
) -> Result<(qvi::Decision, Plan, String)> {
    let kernel = artifact.joint_kernel(&artifact.joint);
    let time = posterior.time;
    let remaining = (end - time).min(proof.operating_seconds_lower());
    let maximum = kernel.review_duration(posterior, remaining)?;
    let shorter = review_plans(
        kernel.maximum_review_seconds,
        artifact.joint.rooted_window.minimum_review_seconds,
    )?;
    let mut candidates = Vec::new();
    for (flow, binding) in &scope.bindings {
        if !binding.plan.commands.is_empty() || binding.successor.is_some() {
            return Err("finite residual closure unexpectedly admitted an intervention".into());
        }
        let mut add_wait = |key: String, seconds: f64| -> Result<()> {
            let value = proof.held_wait_value(flow, seconds)?;
            candidates.push((key, flow.as_str(), seconds, value));
            Ok(())
        };
        add_wait(flow.clone(), maximum)?;
        for (index, &seconds) in shorter.iter().enumerate() {
            if seconds < remaining && time + seconds > time {
                add_wait(format!("{flow}{REVIEW_TAG}{}", index + 1), seconds)?;
            }
        }
    }
    let (key, flow, seconds, value) = candidates
        .iter()
        .max_by(|(ak, _, _, av), (bk, _, _, bv)| {
            av.lower
                .total_cmp(&bv.lower)
                .then_with(|| {
                    (ak == &artifact.baseline_action).cmp(&(bk == &artifact.baseline_action))
                })
                .then_with(|| bk.cmp(ak))
        })
        .ok_or("finite residual closure has no Core-bound wait")?;
    let next_review = (time + seconds).min(end);
    let choice = qvi::Choice::Wait((*flow).to_owned());
    let point = |v: Interval| 0.5 * v.lower + 0.5 * v.upper;
    let root = proof.root_value();
    // The finite graph is closed under modeled marks, not under every Core
    // reconciliation/rebind or stopped-accrual interval. Even a graph of
    // resolved states cannot certify the live controller by itself. Use the
    // same all-flat-mode comparison as the general window for live bounds;
    // keep the stopped-row estimates for model ranking only.
    let policy = JointExitPolicy {
        artifact,
        kernel,
        contract: artifact.validate_joint_exit_contract(&artifact.joint)?,
    };
    let flat = super::continuation_bound::flat_policy_bounds(&policy, state, posterior, now_ns)?;
    let live = flat.as_ref().filter(|v| v.covers_live_wait).map(|v| v.value);
    let mut error_report = qvi::DecisionErrorReport::from_bounds(
        qvi::DecisionContinuation::JointFiniteResidual,
        candidates
            .iter()
            .map(|(key, _, _, value)| qvi::DecisionCandidateBound {
                key: key.clone(),
                estimate: Some(point(*value)),
                upper: live.map(|v| v.upper),
                selectable: true,
            })
            .collect(),
        Some(key.clone()),
        live.map(|v| v.lower),
        vec![
            format!(
                "closed finite same-K flow scope through fixed T/g: [{}, {}], selected stopped row [{}, {}]",
                root.lower, root.upper, value.lower, value.upper
            ),
            format!(
                "finite generator values rank model waits only. Live feedback interval, including flat reconciliation modes and stopped accrual through T/g: {live:?}. Full-horizon physical risk is reported separately when its invariant-resource proof is available"
            ),
            super::continuation_bound::flat_evidence(flat.as_ref()).into(),
            scope.evidence(),
        ],
    )?;
    if let Some(bound) = flat {
        error_report = error_report.with_safe_policy_upper(bound.value.upper)?;
    }
    error_report.full_horizon_path_risk = super::continuation_bound::flat_path_risk_bound(
        &policy, state, posterior, now_ns,
    )?;
    let plan = scope.plan(information.mode, flow)?.clone();
    let hash = controller::fingerprint(&(
        ONLINE_POLICY_VERSION,
        "finite-residual-root",
        artifact.current_joint_kernel_version()?,
        state.sequence,
        now_ns,
        time.to_bits(),
        root,
        &error_report,
        &candidates,
        key,
        &plan,
        next_review.to_bits(),
    ))?;
    Ok((
        qvi::Decision {
            time,
            state: information.clone(),
            choice,
            value: point(*value),
            continuation_value: point(root),
            next_review,
            advantage: None,
            epsilon_a: None,
            error_report,
            residual: None,
            unidentified: true,
        },
        plan,
        hash,
    ))
}

/// Compute-exhaustion policy for reconciled flat states. The structural
/// envelope covers future live feedback through the absolute T and fixed g,
/// independently of the unbuilt diagnostic action graph.
fn structural_wait_decision(
    policy: &WindowPolicy<'_>,
    state: &EngineState,
    information: &qvi::State,
    posterior: &JointPosterior,
    rooted: &JointPosterior,
    now_ns: u64,
    reason: &str,
) -> Result<Option<(qvi::Decision, Plan, String)>> {
    if information.mode != rooted.known_mode
        || information.coordinates != rooted.known_coordinates
        || rooted.known_coordinates != posterior.known_coordinates
    {
        return Ok(None);
    }
    let flow = &policy.artifact.baseline_action;
    let Some(binding) = policy.scope.bindings.get(flow) else {
        return Ok(None);
    };
    if policy.scope.source_mode != information.mode
        || !binding.plan.commands.is_empty()
        || binding.successor.is_some()
    {
        return Ok(None);
    }
    let Some(bound) =
        super::continuation_bound::flat_policy_bounds(&policy.exit(), state, rooted, now_ns)?
            .filter(|bound| bound.covers_live_wait)
    else {
        return Ok(None);
    };
    let time = rooted.time;
    let review = policy.kernel().review_duration(rooted, policy.end - time)?;
    let next_review = (time + review).min(policy.end);
    if !next_review.is_finite() || next_review <= time {
        return Err("structural wait review does not advance physical time".into());
    }
    let value = 0.5 * bound.value.lower + 0.5 * bound.value.upper;
    let mut error_report = qvi::DecisionErrorReport::from_bounds(
        qvi::DecisionContinuation::JointStructuralPolicy,
        vec![qvi::DecisionCandidateBound {
            key: flow.clone(),
            estimate: Some(value),
            upper: Some(bound.value.upper),
            selectable: true,
        }],
        Some(flow.clone()),
        Some(bound.value.lower),
        vec![
            format!("diagnostic sparse graph exhausted its capacity before a usable root decision was available ({reason})"),
            "the compute-exhaustion policy selects the concrete command-free release baseline and reviews on the live scheduler; the structural interval covers future admitted flow switches, flat reconciliation modes and stopped accrual through fixed T/g".into(),
            super::continuation_bound::flat_evidence(Some(&bound)).into(),
            "unsearched intervention values, the full lawful-action optimum remain Unknown. Full-horizon physical risk requires its separate invariant-resource proof".into(),
            policy.scope.evidence(),
        ],
    )?
    .with_safe_policy_upper(bound.value.upper)?;
    error_report.full_horizon_path_risk = super::continuation_bound::flat_path_risk_bound(
        &policy.exit(), state, rooted, now_ns,
    )?;
    let plan = binding.plan.clone();
    let choice = qvi::Choice::Wait(flow.clone());
    let hash = controller::fingerprint(&(
        ONLINE_POLICY_VERSION,
        "structural-compute-exhaustion-wait",
        policy.artifact.current_joint_kernel_version()?,
        policy.contract,
        policy.business_end().to_bits(),
        state.sequence,
        now_ns,
        &policy.root,
        &choice,
        &plan,
        next_review.to_bits(),
        &error_report,
    ))?;
    Ok(Some((
        qvi::Decision {
            time,
            state: information.clone(),
            choice,
            value,
            continuation_value: value,
            next_review,
            advantage: None,
            epsilon_a: None,
            error_report,
            residual: None,
            unidentified: true,
        },
        plan,
        hash,
    )))
}

/// Evaluate the live joint posterior with the certified finite residual
/// operator when in scope, or with the general diagnostic window.
pub(super) fn decision(
    artifact: &Artifact,
    state: &EngineState,
    information: &qvi::State,
    posterior: &JointPosterior,
    time: f64,
    now_ns: u64,
) -> Result<(qvi::Decision, Plan, String)> {
    let runtime = &artifact.joint;
    let window = &runtime.rooted_window;
    if runtime.options.end != artifact.model_time(artifact.expires_ns)?
        || time >= runtime.options.end
        || posterior.time != time
    {
        return Err("joint Bellman state violates fixed absolute T".into());
    }
    let contract = artifact.validate_joint_exit_contract(runtime)?;
    let business_end = runtime.options.end;
    if !window.seconds.is_finite() || window.seconds <= 0.0 || time >= business_end {
        return Err("invalid rooted window or decision at/after the fixed T".into());
    }
    let end = (time + window.seconds).min(business_end);
    let options = qvi::SparseOptions {
        end: if end >= business_end {
            contract.dispose_until
        } else {
            end
        },
        ..window.options.clone()
    };
    let now = server_accounting_time_range(state, now_ns);
    let (rooted, headroom) = artifact.rooted_execution_posterior(state, posterior, now)?;
    let scope = artifact.build_action_scope(state, information, &rooted, now_ns)?;
    if scope.bindings.is_empty() {
        return Err(format!("no Core-bound joint root action; {}", scope.evidence()).into());
    }
    let finite_status = if information.mode != rooted.known_mode
        || information.coordinates != rooted.known_coordinates
        || rooted.known_coordinates != posterior.known_coordinates
    {
        "Unknown: canonical projection differs from the posterior".into()
    } else {
        match residual::FiniteReoptimizationEnvelope::build(artifact, now_ns, &rooted) {
            Ok(Ok(proof)) => {
                return finite_decision(
                    artifact,
                    state,
                    information,
                    &rooted,
                    &scope,
                    &proof,
                    end,
                    now_ns,
                );
            }
            Ok(Err(reason)) => format!("Unknown: {reason:?}"),
            Err(reason) => format!("Unknown: residual verification failed: {reason}"),
        }
    };
    // The diagnostic window accumulates unrestricted and no-new-risk values
    // over the same successors where the direct residual proof is unavailable.
    let policy = WindowPolicy {
        artifact,
        runtime,
        contract,
        window,
        end,
        scope: &scope,
        root: artifact.joint_kernel(runtime).state_key(time, &rooted)?,
    };
    let solution = qvi::solve_sparse(&policy, time, &rooted, &options).and_then(|full| {
        let root = full
            .nodes
            .get(full.root)
            .ok_or("missing rooted window root")?;
        if root.choice.is_none() {
            return Err(format!(
                "{}: root was cut before selecting an action",
                qvi::COMPUTE_DEADLINE
            )
            .into());
        }
        Ok(full)
    });
    let full = match solution {
        Ok(full) => full,
        Err(error) if qvi::compute_deadline(&error.to_string()) => {
            if let Some(decision) = structural_wait_decision(
                &policy,
                state,
                information,
                posterior,
                &rooted,
                now_ns,
                &error.to_string(),
            )? {
                return Ok(decision);
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let root = full
        .nodes
        .get(full.root)
        .ok_or("missing rooted window root")?;
    let safe_root = root.restricted.as_ref();
    // No graph-local result qualifies a new Maker action. Protective actions
    // still use the restricted value and the separate authoritative Core FSM.
    let mut eligible = Vec::new();
    let mut rejection_reasons = Vec::new();
    for action in &root.actions {
        let (base, _) = split_review(&action.id)?;
        let plan = scope.plan(posterior.known_mode, base)?;
        if !Artifact::adds_risk(plan) {
            if let Some(restricted) = &action.restricted {
                eligible.push((action, restricted.value));
            } else {
                rejection_reasons.push(format!(
                    "{}: no continuation in the no-new-risk graph",
                    action.id
                ));
            }
            continue;
        }
        let requests = now.is_some_and(|time| root_requests_admitted(plan, &state.requests, time));
        let evidence = artifact.action_evidence_summaries.iter().any(|summary| {
            summary.mode == posterior.known_mode
                && summary.action_id == base
                && summary.valid_from_ns <= now_ns
                && summary.valid_until_ns >= artifact.expires_ns
        });
        // Neither the full graph's greedy policy nor its restricted value
        // proves economic dominance over all lawful no-new-risk policies.
        // Only the current request and own-action evidence are visible here.
        rejection_reasons.push(format!(
            "{}: risk=true, requests={requests}, evidence={evidence}, executable advantage=Unknown, same-policy path risk=Unknown",
            action.id,
        ));
    }
    let selectable: std::collections::BTreeSet<_> = eligible
        .iter()
        .map(|(action, _)| action.id.as_str())
        .collect();
    let (chosen, chosen_value) = eligible
        .into_iter()
        .max_by(|(a, av), (b, bv)| {
            av.total_cmp(bv)
                .then_with(|| {
                    (a.id == artifact.baseline_action).cmp(&(b.id == artifact.baseline_action))
                })
                .then_with(|| b.id.cmp(&a.id))
        })
        .ok_or("no no-new-risk action in the rooted window; protective handling required")?;
    let mode = artifact
        .model
        .modes
        .get(information.mode)
        .ok_or("known joint mode missing")?;
    let (chosen_base, chosen_review) = split_review(&chosen.id)?;
    let is_flow = |id: &str| -> Result<bool> {
        let base = split_review(id)?.0;
        Ok(mode.flows.iter().any(|flow| flow.id == base))
    };
    let choice = if mode.flows.iter().any(|flow| flow.id == chosen_base) {
        qvi::Choice::Wait(chosen_base.to_owned())
    } else if chosen_review.is_none() && mode.interventions.iter().any(|a| a.id == chosen_base) {
        qvi::Choice::Intervene(chosen_base.to_owned())
    } else {
        return Err("joint chosen action absent from known execution mode".into());
    };
    let plan = scope.plan(information.mode, chosen_base)?.clone();
    let mut flow_values = Vec::new();
    let mut first_arrival_known = 0;
    let mut first_arrival_unknown = 0;
    let mut first_arrival_max: Option<f64> = None;
    for action in &root.actions {
        if !is_flow(&action.id)? {
            continue;
        }
        if let Some(restricted) = &action.restricted {
            flow_values.push(restricted.value);
        }
        if let Some(error) = action.first_arrival_numerical_error {
            first_arrival_known += 1;
            first_arrival_max = Some(first_arrival_max.map_or(error, |upper| upper.max(error)));
        } else {
            first_arrival_unknown += 1;
        }
    }
    let first_arrival_max =
        first_arrival_max.map_or_else(|| "Unknown".into(), |upper| format!("{upper:e}"));
    let continuation_value = flow_values
        .into_iter()
        .max_by(f64::total_cmp)
        .unwrap_or(chosen_value);
    // This point comparison is model-local and deliberately not an economic
    // certificate; report `safe_policy_advantage` as Unknown below.
    let advantage =
        (chosen.id != artifact.baseline_action).then_some(chosen_value - continuation_value);
    if advantage.is_some_and(|v| !v.is_finite()) {
        return Err("rooted window diagnostic advantage overflow".into());
    }
    // For a wait, commit only the root review, clipped exactly as in
    // WindowPolicy::actions. After an intervention execution conditions on
    // the release baseline, not the first hypothetical successor's choice.
    let kernel = artifact.joint_kernel(runtime);
    let remaining = end - time;
    let (held_flow, review) = match &choice {
        qvi::Choice::Wait(flow) => {
            let review = match chosen_review {
                None => kernel.review_duration(&rooted, remaining)?,
                Some(k) => {
                    *review_plans(kernel.maximum_review_seconds, window.minimum_review_seconds)?
                        .get(k - 1)
                        .filter(|review| **review < remaining)
                        .ok_or("review action index outside the modeled root review plans")?
                }
            };
            (flow.as_str(), review)
        }
        qvi::Choice::Intervene(_) => (
            artifact.baseline_action.as_str(),
            kernel.review_duration(&rooted, remaining)?,
        ),
        _ => return Err("rooted window cannot choose a terminal action before T".into()),
    };
    let next_review = (time + review).min(end);
    if !next_review.is_finite() || next_review <= time {
        return Err("joint review does not advance physical time".into());
    }
    // Root decision identity for proposal replay only. The proposal already
    // binds the artifact, posterior, facts and authority; this adds the
    // chosen review and actual held flow, without claiming rollout coverage.
    let hash = controller::fingerprint(&(
        (ONLINE_POLICY_VERSION, "root-proposal"),
        &full.model_version,
        &options,
        state.sequence,
        now_ns,
        time.to_bits(),
        now,
        headroom,
        &root.actions,
        &chosen.id,
        &choice,
        &plan,
        held_flow,
        next_review.to_bits(),
        safe_root.map(|safe| safe.value.to_bits()),
        safe_root.and_then(|safe| safe.error.map(f64::to_bits)),
    ))?;
    let flat =
        super::continuation_bound::flat_policy_bounds(&policy.exit(), state, &rooted, now_ns)?;
    let live_flow_value = flat
        .as_ref()
        .filter(|bound| {
            bound.covers_live_wait
                && matches!(choice, qvi::Choice::Wait(_))
                && plan.commands.is_empty()
                && information.mode == rooted.known_mode
                && information.coordinates == rooted.known_coordinates
                && rooted.known_coordinates == posterior.known_coordinates
        })
        .map(|bound| bound.value);
    let mut error_report = qvi::DecisionErrorReport::from_bounds(
        qvi::DecisionContinuation::JointRootedWindow,
        root.actions
            .iter()
            .map(|action| qvi::DecisionCandidateBound {
                key: action.id.clone(),
                estimate: Some(action.restricted.as_ref().map_or(action.value, |safe| safe.value)),
                upper: live_flow_value.map(|v| v.upper),
                selectable: selectable.contains(action.id.as_str()),
            })
            .collect(),
        Some(chosen.id.clone()),
        live_flow_value.map(|v| v.lower),
        vec![
            format!("root action diagnostics use Core prefixes, request-budget observations and fixed-T continuation. Selection exclusions: {}", rejection_reasons.join(" | ")),
            "no counterfactual decision-to-durable-attempt law is released; forecast Prepared states do not start venue hazards without an attempt, and their estimates are not evidence of post-send wealth or risk".into(),
            format!("finite reoptimization envelope: {finite_status}"),
            format!(
                "root waits: first-arrival L1 bound known for {first_arrival_known}, Unknown for {first_arrival_unknown}; maximum known bound {first_arrival_max}. The deterministic timer comparison can prove exact agreement. A filtered FSP certificate alone does not bound the wait mesh or its Bellman continuation"
            ),
            format!(
                "fixed-T Bellman solved from the live joint posterior over [t, min(t + {} s, T)]; same K, same disposal g after T",
                window.seconds
            ),
            "numerical cuts require a same-K continuation through T/g. Each cut still requires a separate same-policy path-risk proof".into(),
            "the solver has no verified full lawful-action cover or omitted-action Q upper bound".into(),
            format!("command-free live feedback envelope through fixed T/g: {live_flow_value:?}; includes arbitrary predictable flow switches and stopped accrual"),
            super::continuation_bound::flat_evidence(flat.as_ref()).into(),
            scope.evidence(),
            "successor actions are model-local; no-new-risk root actions use the restricted continuation, and neither graph certifies live reoptimization".into(),
            format!(
                "request headroom: the graph starts with {headroom} conservative command units and credits no refill; root request diagnostics consult the current ledger, while all actual plans remain subject to Core admission"
            ),
            format!(
            "root wait review uses its selected plan (D/2^k >= {} s for shorter reviews); after an intervention the held flow is the release baseline until the live scheduler calls for a new decision, not a recorded successor action",
            window.minimum_review_seconds
        ),
        ],
    )?;
    if let Some(bound) = flat {
        error_report = error_report.with_safe_policy_upper(bound.value.upper)?;
    }
    if matches!(choice, qvi::Choice::Wait(_))
        && plan.commands.is_empty()
        && information.mode == rooted.known_mode
        && information.coordinates == rooted.known_coordinates
        && rooted.known_coordinates == posterior.known_coordinates
    {
        error_report.full_horizon_path_risk = super::continuation_bound::flat_path_risk_bound(
            &policy.exit(), state, &rooted, now_ns,
        )?;
    }
    let hash = controller::fingerprint(&(hash, &error_report))?;
    Ok((
        qvi::Decision {
            time,
            state: information.clone(),
            choice,
            value: chosen_value,
            continuation_value,
            next_review,
            advantage,
            epsilon_a: None,
            error_report,
            residual: None,
            unidentified: true,
        },
        plan,
        hash,
    ))
}
