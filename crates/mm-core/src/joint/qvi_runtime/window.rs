//! Fixed-T Bellman window rooted at the live joint posterior (#107 item 1).
//!
//! The exact alpha continuation is a finite graph of the states reachable
//! from the release seed. A live posterior (actual prices, Hawkes memory,
//! depth imbalance, resources, an arbitrary clock) is almost never one of its
//! nodes, so a decision there is `OutsideSupport`; and a graph from the seed
//! to a T hours away exceeds every depth bound. Here every decision solves
//! the same fixed-T problem from the actual posterior over [t, W],
//! W = min(t + seconds, T), with the same joint kernel K and, at and after T,
//! the same disposal policy g up to `dispose_until`. At a window end W < T
//! the continuation uses a same-T/g wealth envelope where available. In the
//! closed command-free finite model, a two-sided residual envelope covers
//! any in-scope reoptimization, without transferring the graph's greedy
//! choices, operator errors or path risk to the live controller. Real
//! fallbacks and ordinary new risk remain unqualified.
//!
//! The review plan δ is part of the action (final design §8.1, a = (u, δ)):
//! every wait flow is offered with δ = D / 2^k for k = 0, 1, ... while
//! δ >= `minimum_review_seconds` (D the release's maximum review), and the
//! Bellman maximum chooses among them. The next decision is the first of an
//! observation, δ and T. Review times off this set stay an explicit scope gap.
use super::*;

const REVIEW_TAG: &str = "@review:";
pub(super) const ONLINE_POLICY_VERSION: &str = "joint-rooted-window-reoptimization-envelope-v2";
pub(super) const UNBOUND_ONLINE_CONTINUATION: &str = "OnlineContinuationUnbound: the live controller reoptimizes from fresh facts; no executable-policy certificate covers that continuation, and the recorded graph policy is not enforced";

const FLAT_CERTIFICATE_VERSION: &str = "flat-rooted-online-certificate-v2";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlineBoundsUnavailable {
    OutsideRootedWindow,
    UnboundRoot,
    MissingFlatAuthority,
    Model(residual::Unavailable),
}

/// Incremental model money through the same absolute T and resolved g. The
/// safe upper covers economic no-new-risk policies in the reconciled flat
/// invariant, including protection independently of request refill. The lower
/// remains unknown without a certificate for the installed controller and its
/// fallback behavior through T/g.
/// Both are conditional on the same release, single writer/account and no
/// external account activity or separately authorized risk-adding experiment.
/// They do not certify path-risk budgets, statistical support or send authority.
#[derive(Debug, Clone)]
pub struct FlatOnlineBounds {
    pub policy_version: &'static str,
    pub artifact_sha256: String,
    pub value_sha256: String,
    pub kernel_version: String,
    pub exit_version: String,
    pub posterior_sha256: String,
    pub authority_sha256: String,
    pub engine_sequence: u64,
    pub checked_ns: u64,
    pub terminal_ns: u64,
    pub held_flow: Option<String>,
    pub reachable_modes: usize,
    pub safe_policy_upper: f64,
    /// None until the actual online continuation and its fallback behavior
    /// have an executable-policy certificate through the fixed T and g.
    pub online_policy_lower: Option<f64>,
}

pub(super) fn certify_online_bounds(
    artifact: &Artifact,
    state: &EngineState,
    now_ns: u64,
) -> Result<std::result::Result<FlatOnlineBounds, OnlineBoundsUnavailable>> {
    use OnlineBoundsUnavailable::*;

    let Some(runtime) = artifact.joint.as_ref().filter(|j| j.rooted_window.is_some()) else {
        return Ok(Err(OutsideRootedWindow));
    };
    if now_ns < artifact.time_origin_ns || now_ns >= artifact.expires_ns {
        return Ok(Err(OutsideRootedWindow));
    }
    let time = artifact.model_time(now_ns)?;
    if artifact.model_time(artifact.expires_ns)? != runtime.options.end {
        return Err("flat online certificate requires the artifact's fixed T".into());
    }
    let (Some(installed), Some(posterior), Some(information)) = (
        state.continuous.as_ref(),
        state.continuous_joint.as_ref(),
        state.continuous_state.as_ref(),
    ) else {
        return Ok(Err(UnboundRoot));
    };
    if state.clock_ns != now_ns
        || state.continuous_time != Some(time)
        || posterior.time != time
        || information.mode != posterior.known_mode
        || information.coordinates != posterior.known_coordinates
        || state.check_model_available().is_err()
        || state.continuous_sources.as_ref().is_none_or(|filtered| {
            filtered.source_sequences != state.source_sequences
                || filtered.public_sources != state.public_sources
        })
        || installed.identity()?.0 != artifact.identity()?.0
        || artifact.binding.mode_signatures.get(information.mode)
            != Some(&artifact.execution_signature(state)?)
    {
        return Ok(Err(UnboundRoot));
    }
    let Some(authority_sha256) = artifact.flat_safe_authority(state, now_ns)? else {
        return Ok(Err(MissingFlatAuthority));
    };
    let policy = JointExitPolicy {
        kernel: artifact.joint_kernel(runtime),
        artifact,
        contract: artifact.validate_joint_exit_contract(runtime)?,
        tails: None,
    };
    let flat = match residual::FlatSafeClosure::verify(&policy, posterior)? {
        Ok(flat) => flat,
        Err(reason) => return Ok(Err(Model(reason))),
    };
    // Closure of the modeled flows does not establish which actions the live
    // controller and its fallbacks will actually execute after fresh facts,
    // authority expiry, or a failed reoptimization. In particular it does not
    // bind a policy through T/g or establish the costs of those fallbacks.
    // Keep the lower unknown until those execution semantics are certified.
    let held_flow = state.continuous_flow.clone();
    let online_policy_lower = None;
    Ok(Ok(FlatOnlineBounds {
        policy_version: FLAT_CERTIFICATE_VERSION,
        artifact_sha256: artifact.identity()?.0,
        value_sha256: artifact.value_hash()?,
        kernel_version: artifact.joint_kernel_version(runtime)?,
        exit_version: policy.version()?,
        posterior_sha256: controller::fingerprint(posterior)?,
        authority_sha256,
        engine_sequence: state.sequence,
        checked_ns: now_ns,
        terminal_ns: artifact.expires_ns,
        held_flow,
        reachable_modes: flat.reachable_modes(),
        safe_policy_upper: 0.0,
        online_policy_lower,
    }))
}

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

struct WindowValueBounds<'a> {
    template: Option<&'a super::continuation_bound::ContinuationBound>,
    finite: Option<&'a residual::FiniteReoptimizationEnvelope<'a>>,
}

struct WindowPolicy<'a> {
    artifact: &'a Artifact,
    runtime: &'a JointRuntime,
    contract: &'a JointExitContract,
    window: &'a RootedWindowContract,
    /// Business window end W (<= T).
    end: f64,
    bound: Option<WindowValueBounds<'a>>,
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
            tails: None,
        }
    }
    fn business_end(&self) -> f64 {
        self.runtime.options.end
    }
    fn finite_leaf(
        &self,
        time: f64,
        state: &JointPosterior,
    ) -> Result<Option<qvi::SparseTerminal>> {
        let Some(proof) = self.bound.as_ref().and_then(|bounds| bounds.finite) else {
            return Ok(None);
        };
        Ok(proof
            .at_cut(time, self.business_end(), state)?
            .and_then(|interval| enclosed_leaf(interval.lower, interval.upper)))
    }
}

impl qvi::SparseInformationModel for WindowPolicy<'_> {
    type State = JointPosterior;
    fn version(&self) -> Result<String> {
        controller::fingerprint(&(
            "joint-rooted-window-v4",
            self.artifact.time_origin_ns,
            self.artifact.joint_kernel_version(self.runtime)?,
            self.contract,
            self.window.seconds.to_bits(),
            self.window.value_rate_upper.map(f64::to_bits),
            self.window.minimum_review_seconds.to_bits(),
            "shared-full-restricted-v2",
            self.bound
                .as_ref()
                .is_some_and(|bounds| bounds.finite.is_some()),
            self.end.to_bits(),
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
    fn terminal(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        if time >= self.contract.dispose_until {
            if let Some(leaf) = self.finite_leaf(time, state)? {
                return Ok(leaf);
            }
            return qvi::SparseInformationModel::terminal(&self.exit(), time, state);
        }
        if time >= self.business_end() || time != self.end {
            return Err("rooted window terminal off its fixed window end".into());
        }
        Ok(self
            .budget_leaf(time, state)?
            .unwrap_or(qvi::SparseTerminal {
                value: 0.0,
                error: None,
            }))
    }
    fn actions(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
    ) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        if time >= self.business_end() {
            return qvi::SparseInformationModel::actions(&self.exit(), time, remaining, state);
        }
        let remaining = remaining.min(self.business_end() - time);
        let kernel = self.kernel();
        let mut actions = qvi::SparseInformationModel::actions(&kernel, time, remaining, state)?;
        let flows = &self
            .artifact
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?
            .flows;
        let plans = review_plans(
            kernel.maximum_review_seconds,
            self.window.minimum_review_seconds,
        )?;
        let mut reviews = Vec::new();
        for action in &actions {
            if !flows.iter().any(|flow| flow.id == action.id) {
                continue;
            }
            for (index, review) in plans.iter().enumerate() {
                // A plan at or beyond the remaining horizon is the base flow.
                if *review >= remaining {
                    continue;
                }
                let mut variant =
                    kernel.selected_review(time, remaining, state, &action.id, *review)?;
                variant.id = format!("{}{REVIEW_TAG}{}", action.id, index + 1);
                reviews.push(variant);
            }
        }
        actions.extend(reviews);
        // Request headroom coordinate (a Core resource set from the actual
        // ledger at the root, consumed by each new/amended order): a
        // risk-adding intervention needing more than remains is not lawful.
        if let Some(axis) = request_axis(self.artifact) {
            let remaining = state.known_coordinates.get(axis).copied().unwrap_or(0.0);
            let mut kept = Vec::with_capacity(actions.len());
            for action in actions {
                let (base, _) = split_review(&action.id)?;
                let (risk, total) = order_commands(self.artifact, state.known_mode, base);
                // Commands that only lower risk are never refused here: they
                // still consume units, so later risk is checked against what
                // they leave.
                if risk == 0 || total as f64 <= remaining {
                    kept.push(action);
                }
            }
            return Ok(kept);
        }
        Ok(actions)
    }
    /// Certified enclosure of an unexpanded state (anytime search, #110):
    /// every admissible policy from it earns in [−Ū_abs, Ū] to the disposal
    /// end (MATHEMATICAL_ACCEPTANCE §14–15); value the midpoint, error the
    /// half width. None without a certified continuation bound.
    fn budget_leaf(
        &self,
        time: f64,
        state: &JointPosterior,
    ) -> Result<Option<qvi::SparseTerminal>> {
        if let Some(leaf) = self.finite_leaf(time, state)? {
            return Ok(Some(leaf));
        }
        let Some(bound) = self.bound.as_ref().and_then(|bounds| bounds.template) else {
            return Ok(None);
        };
        let horizon = self.contract.dispose_until - time;
        match (
            bound.upper(state, horizon)?,
            bound.absolute(state, horizon)?,
        ) {
            (Some(upper), Some(absolute)) => Ok(enclosed_leaf(-absolute, upper)),
            _ => Ok(None),
        }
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
    artifact
        .binding
        .features
        .iter()
        .position(|f| matches!(f, Feature::RemainingRequests))
        .map(|i| i + artifact.model.hidden_states - 1)
}

/// Coverage from decision through dispatch under this clock proof. The
/// driver's send-time reservation is still checked against fresh facts.
fn server_accounting_time_range(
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

/// (new or amended orders, all commands) an action's executable template
/// sends.
fn order_commands(artifact: &Artifact, mode: usize, id: &str) -> (usize, usize) {
    artifact.execution.as_ref().map_or((0, 0), |execution| {
        execution
            .templates
            .iter()
            .find(|t| t.mode == mode && t.action_id == id)
            .map_or((0, 0), |t| {
                let risk = t
                    .commands
                    .iter()
                    .filter(|c| {
                        matches!(
                            c.action,
                            super::super::parametric::TemplateAction::Post { .. }
                                | super::super::parametric::TemplateAction::Amend { .. }
                        )
                    })
                    .count();
                (risk, t.commands.len())
            })
    })
}
/// Exact Core admission of a root action's template at decision time: every
/// command with its own kind's cost vector and purpose, in template order,
/// on a clone of the actual ledger (#187). Missing cost kinds or an
/// unbound network command refuse.
fn root_requests_admitted(
    artifact: &Artifact,
    requests: &crate::request_budget::ManagedRequests,
    mode: usize,
    id: &str,
    time: crate::request_budget::TimeRange,
) -> bool {
    use super::super::parametric::TemplateAction;
    use crate::request_budget::Purpose;
    let Some(template) = artifact.execution.as_ref().and_then(|execution| {
        execution
            .templates
            .iter()
            .find(|t| t.mode == mode && t.action_id == id)
    }) else {
        return artifact
            .model
            .plan(mode, id)
            .is_ok_and(|plan| plan.commands.is_empty());
    };
    let mut commands = Vec::with_capacity(template.commands.len());
    for command in &template.commands {
        let (kind, purpose) = match command.action {
            TemplateAction::Post { .. } => ("place", Purpose::IncreaseRisk),
            TemplateAction::Amend { .. } => ("amend", Purpose::IncreaseRisk),
            TemplateAction::Cancel { .. } => ("cancel", Purpose::Safety),
            TemplateAction::Reduce { .. } => ("reduce", Purpose::Safety),
        };
        let Some(costs) = requests.command_costs.get(kind) else {
            return false;
        };
        commands.push((costs, purpose));
    }
    requests.budget.admits_sequence(&commands, time)
}
fn mode_is_flow(artifact: &Artifact, mode: usize, id: &str) -> Result<bool> {
    Ok(artifact
        .model
        .modes
        .get(mode)
        .ok_or("known joint mode missing")?
        .flows
        .iter()
        .any(|flow| flow.id == id))
}

/// Three-valued path-risk screen for the recorded graph policy only
/// (final design §6.5, roadmap P0-A). This is not live action admission.
///
/// Every node the solved policy reaches after it, with every branch of
/// positive mass, must carry path resources with no boundary hit and no
/// unknown crossing, margin or continuous-path latch. Without a path-risk
/// certificate covering the fixed T and g the risk is unknown and the action
/// is not admitted. Absence of successors/choice is never treated as Clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathAdmissibility {
    /// Every visited positive-mass branch in the recorded graph is Clear,
    /// and its leaves resolve at the disposal horizon. Does not certify
    /// the graph's support or its equivalence to the online policy.
    Admissible,
    /// No path-risk contract, or some reachable branch has unknown path risk
    /// or no path-risk record: the action must not add risk.
    Unknown,
    /// Some reachable branch has a path-risk hit (boundary, margin, ADL,
    /// crossing, or latch): the action is inadmissible.
    Inadmissible,
}

/// Same-kernel path risk of a risk-adding root action (final design §6.5):
/// every node the solved policy reaches after it, with every branch of
/// positive mass, must carry path resources with no boundary hit and no
/// unknown crossing, margin or continuous-path latch. Without a path
/// contract the risk is unknown and the action is not admitted.
fn path_admissible(
    policy: &WindowPolicy<'_>,
    solution: &qvi::SparseSolution<JointPosterior>,
    action: &qvi::SparseActionValue,
) -> PathAdmissibility {
    if policy.runtime.law.path_risk.is_none() || action.successors.is_empty() {
        return PathAdmissibility::Unknown;
    }
    let mut stack: Vec<usize> = action.successors.clone();
    stack.push(solution.root);
    let mut seen = std::collections::BTreeSet::new();
    while let Some(index) = stack.pop() {
        if !seen.insert(index) {
            continue;
        }
        let Some(node) = solution.nodes.get(index) else {
            return PathAdmissibility::Inadmissible;
        };
        for branch in &node.state.branches {
            if branch.mass <= 0.0 {
                continue;
            }
            // The one path-risk status: any hit or any unknown resource,
            // history, coordinate tube or margin is not admissible.
            match &branch.path_risk {
                Some(risk) => match risk.status() {
                    crate::risk::PathRiskStatus::Clear => {}
                    crate::risk::PathRiskStatus::Unknown => {
                        return PathAdmissibility::Unknown;
                    }
                    crate::risk::PathRiskStatus::Hit => {
                        return PathAdmissibility::Inadmissible;
                    }
                },
                None => return PathAdmissibility::Unknown,
            }
        }
        if index == solution.root {
            continue;
        }
        if let Some(choice) = &node.choice {
            let Some(next) = node.actions.iter().find(|a| &a.id == choice) else {
                return PathAdmissibility::Unknown;
            };
            if next.successors.is_empty() {
                return PathAdmissibility::Unknown;
            }
            stack.extend(next.successors.iter().copied());
        } else if node.time != policy.contract.dispose_until
            || !matches!(policy.exit().resolved(&node.state), Ok(true))
        {
            // Budget leaves, window tails and unresolved terminal value
            // lookups have no certificate for the omitted continuation.
            return PathAdmissibility::Unknown;
        }
    }
    PathAdmissibility::Admissible
}

/// The joint decision at the live posterior: full and no-new-risk window
/// solves from the actual state, the gate between them, and the report.
pub(super) fn decision(
    artifact: &Artifact,
    state: &EngineState,
    information: &qvi::State,
    posterior: &JointPosterior,
    runtime: &JointRuntime,
    window: &RootedWindowContract,
    time: f64,
    now_ns: u64,
) -> Result<(qvi::Decision, String)> {
    // The residual envelope and continuation cache are built from the
    // artifact's installed runtime. Do not combine either with a decision
    // evaluated against a different kernel or disposal contract.
    if !artifact
        .joint
        .as_ref()
        .is_some_and(|installed| std::ptr::eq(installed, runtime))
    {
        return Err("rooted window runtime does not match the artifact".into());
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
    let certified = artifact.continuation_bound();
    let bound = certified.ok();
    // Do not certify from a canonical projection different from the
    // posterior actually supplied to K. Resource replacement below is also
    // excluded by the residual verifier's fixed-resource guard.
    let (finite, finite_status) = if information.mode != posterior.known_mode
        || information.coordinates != posterior.known_coordinates
    {
        (
            None,
            "Unknown: canonical projection differs from the posterior".into(),
        )
    } else {
        match residual::FiniteReoptimizationEnvelope::build(artifact, now_ns, posterior) {
            Ok(Ok(proof)) => {
                let value = proof.root_value();
                (
                    Some(proof),
                    format!(
                        "model-only continuation [{}, {}], model safe-policy upper {}",
                        value.lower, value.upper, value.upper
                    ),
                )
            }
            Ok(Err(reason)) => (None, format!("Unknown: {reason:?}")),
            Err(reason) => (
                None,
                format!("Unknown: residual verification failed: {reason}"),
            ),
        }
    };
    let finite_root = finite.as_ref().map(|proof| proof.root_value());
    let policy = WindowPolicy {
        artifact,
        runtime,
        contract,
        window,
        end,
        bound: Some(WindowValueBounds {
            template: bound,
            finite: finite.as_ref(),
        }),
    };
    // One graph: every action's value and the no-new-risk policy's value are
    // accumulated on the same successors and terminal subproblems (#110).
    // Actual request headroom (the real multi-window ledger, protection
    // reserve and throttle): a risk-adding root action needing more new or
    // amended orders than it admits is not executable now.
    //
    let now = server_accounting_time_range(state, now_ns);
    // The request axis is one scalar consumed by every command. Its unit is
    // the per-dimension maximum c̄ of the place/amend/cancel/reduce cost
    // vectors, and its start the ledger's admissible count of c̄ with the
    // risk-increasing reserve: any mix of n <= that many commands costs at
    // most n · c̄ per dimension, so it fits (#187). Conservative when kinds
    // differ, and no refill inside the window is assumed. The root actions
    // themselves are checked exactly below.
    let mut unit = crate::request_budget::Costs::new();
    for kind in ["place", "amend", "cancel", "reduce"] {
        if let Some(costs) = state.requests.command_costs.get(kind) {
            for (dimension, cost) in costs {
                let entry = unit.entry(dimension.clone()).or_insert(0);
                *entry = (*entry).max(*cost);
            }
        }
    }
    let headroom = if let Some(now) = now
        && state.requests.command_costs.contains_key("place")
        && state.requests.command_costs.contains_key("amend")
        && state.requests.command_costs.contains_key("cancel")
    {
        state
            .requests
            .budget
            .admissible_count(&unit, now)
            .unwrap_or(0)
    } else {
        0
    };
    // The root carries the ledger's actual headroom on the request axis.
    let mut rooted = posterior.clone();
    if let Some(axis) = request_axis(artifact) {
        let value = headroom as f64;
        if let Some(c) = rooted.known_coordinates.get_mut(axis) {
            *c = value;
        }
        for branch in &mut rooted.branches {
            if let Some(c) = branch.state.coordinates.get_mut(axis) {
                *c = value;
            }
        }
    }
    let full = qvi::solve_sparse(&policy, time, &rooted, &options)?;
    let root = full
        .nodes
        .get(full.root)
        .ok_or("missing rooted window root")?;
    let safe_root = root.restricted.as_ref();
    // Template-scope Q uppers are still useful diagnostics. They are not
    // lowers for the live controller (MATHEMATICAL_ACCEPTANCE §15).
    let horizon = contract.dispose_until - time;
    let mut certified_q = std::collections::BTreeMap::new();
    let state_upper = match (finite_root, bound) {
        (Some(value), _) => Some(value.upper),
        (None, Some(bound)) => bound.upper(posterior, horizon)?,
        (None, None) => None,
    };
    let kernel = artifact.joint_kernel(runtime);
    for action in &root.actions {
        let (base, _) = split_review(&action.id)?;
        let upper = if mode_is_flow(artifact, posterior.known_mode, base)? {
            state_upper
        } else if let Some(bound) = bound {
            let step = kernel.selected_action(time, horizon, posterior, base)?;
            match step.outcomes.as_slice() {
                [outcome] => bound
                    .upper(&outcome.state, horizon)?
                    .map(|upper| (outcome.reward + upper).next_up()),
                _ => None,
            }
        } else {
            None
        };
        certified_q.insert(action.id.clone(), upper);
    }
    let certified_upper =
        |action: &qvi::SparseActionValue| certified_q.get(&action.id).copied().flatten();

    // The flat safe upper is not an unrestricted candidate Q upper.
    // Keep the full and restricted graph estimates for diagnostics, but
    // choose only roots that do not add risk. Even a positive model-local
    // lower with a clear graph and a lawful root does not bind later live
    // actions, reviews, request refreshes, or protection fallbacks.
    let mut graph_screen_passes = 0usize;
    let mut eligible = Vec::new();
    for action in &root.actions {
        let (base, _) = split_review(&action.id)?;
        if !artifact.adds_risk_offline(posterior.known_mode, base)? {
            eligible.push(action);
        } else if path_admissible(&policy, &full, action) == PathAdmissibility::Admissible
            && now.is_some_and(|now| {
                root_requests_admitted(artifact, &state.requests, posterior.known_mode, base, now)
            })
        {
            graph_screen_passes += 1;
        }
    }
    let selectable: std::collections::BTreeSet<_> =
        eligible.iter().map(|action| action.id.as_str()).collect();
    let chosen = eligible
        .into_iter()
        .max_by(|a, b| {
            a.value
                .total_cmp(&b.value)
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
    let plan = artifact.plan_for(information.mode, chosen_base, information, state)?;
    if Artifact::adds_risk(&plan) {
        return Err(UNBOUND_ONLINE_CONTINUATION.into());
    }
    let mut flow_values = Vec::new();
    for action in &root.actions {
        if is_flow(&action.id)? {
            flow_values.push(action.value);
        }
    }
    let continuation_value = flow_values
        .into_iter()
        .max_by(f64::total_cmp)
        .unwrap_or(chosen.value);
    let rounded_advantage = safe_root.map(|safe| chosen.value - safe.value);
    let advantage = rounded_advantage.filter(|_| chosen.id != artifact.baseline_action);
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
        (ONLINE_POLICY_VERSION, "root-proposal", finite_root),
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
    // A bound for the already-held flow applies to this candidate only when
    // committing it leaves that flow and the physical account unchanged. The
    // graph may replace the request coordinate, so also require an identical
    // posterior rather than transferring a bound to a different root.
    let online_bounds = artifact
        .certify_rooted_online_bounds(state, now_ns)
        .ok()
        .and_then(std::result::Result::ok)
        .filter(|certificate| {
            matches!(&choice, qvi::Choice::Wait(flow) if Some(flow.as_str()) == certificate.held_flow.as_deref())
                && plan.commands.is_empty()
                && certificate.engine_sequence == state.sequence
                && certificate.checked_ns == now_ns
                && certificate.terminal_ns == artifact.expires_ns
                && controller::fingerprint(&rooted).ok().as_deref()
                    == Some(certificate.posterior_sha256.as_str())
        });
    let chosen_lower = online_bounds
        .as_ref()
        .and_then(|certificate| certificate.online_policy_lower)
        .filter(|lower| certified_upper(chosen).is_none_or(|upper| *lower <= upper));
    let mut error_report = qvi::DecisionErrorReport::from_bounds(
        qvi::DecisionContinuation::JointRootedWindow,
        root.actions
            .iter()
            .map(|action| qvi::DecisionCandidateBound {
                key: action.id.clone(),
                estimate: Some(action.value),
                upper: certified_upper(action),
                selectable: selectable.contains(action.id.as_str()),
            })
            .collect(),
        Some(chosen.id.clone()),
        chosen_lower,
        vec![
            format!("{UNBOUND_ONLINE_CONTINUATION}; {graph_screen_passes} risk candidate(s) passed the recorded-graph path and root-request screens only"),
            if chosen_lower.is_some() {
                format!("finite reoptimization envelope: {finite_status}; online policy lower certified, path-risk clearance and real safe-action coverage remain unknown")
            } else {
                format!("finite reoptimization envelope: {finite_status}; no live executable-policy lower, path-risk clearance or real safe-action coverage")
            },
            format!(
                "fixed-T Bellman solved from the live joint posterior over [t, min(t + {} s, T)]; same K, same disposal g after T",
                window.seconds
            ),
            match (finite_root, certified) {
                (Some(_), _) => "proved finite window/budget cuts use the same-K residual envelope through fixed T/g; it certifies neither path risk at the cut nor the first-arrival operator".into(),
                (None, Ok(_)) => "window-end continuation uses the template wealth envelope through T/g; path risk remains Unknown at the cut".into(),
                (None, Err(reason)) => format!("window-end continuation value and path risk are Unknown: {reason}"),
            },
            if bound.is_some() {
                "template-scope Q uppers are model diagnostics; neither a template advantage gap nor a full lawful-action scope gap is known without a bound on the continuation actually run".into()
            } else {
                "supplied price offsets, quantities, levels and management combinations have no verified full lawful-action cover or omitted-action Q upper bound".into()
            },
            format!(
                "request headroom: the graph starts with {headroom} conservative command units and credits no refill; model-local risk screens consult the current ledger, while all actual plans remain subject to Core admission"
            ),
            format!(
            "root wait review uses its selected plan (D/2^k >= {} s for shorter reviews); after an intervention the held flow is the release baseline until the live scheduler calls for a new decision, not a recorded successor action",
            window.minimum_review_seconds
        ),
        ],
    )?;
    if let Some(certificate) = online_bounds.as_ref() {
        error_report.safe_policy_advantage = qvi::SafePolicyAdvantage::certify(
            chosen_lower,
            Some(certificate.safe_policy_upper),
        );
    }
    Ok((
        qvi::Decision {
            time,
            state: information.clone(),
            choice,
            value: chosen.value,
            continuation_value,
            next_review,
            advantage,
            epsilon_a: None,
            error_report,
            residual: None,
            unidentified: true,
        },
        hash,
    ))
}

#[cfg(test)]
mod path_admission_tests {
    use super::*;
    use crate::risk::{
        PathInterval, PathRiskContract, PathRiskInitial, PathRiskState, RiskMandate,
    };

    #[test]
    fn verified_candidate_retains_independent_value_qualification_gaps() {
        let (mut artifact, posterior) = super::super::runtime_invariants::terminal_fixture();
        let runtime = artifact.joint.as_mut().unwrap();
        runtime.rooted_window = Some(RootedWindowContract {
            seconds: 0.5,
            seed: posterior,
            value_rate_upper: None,
            minimum_review_seconds: 0.1,
            options: runtime.options.clone(),
        });

        let missing_without_proof = artifact.value_errors_for_policy(false);
        let missing_with_proof = artifact.value_errors_for_policy(true);
        for error in [
            "joint_statistical_scope",
            "joint_path_risk",
            "joint_adl_and_exit_branches",
        ] {
            assert!(missing_with_proof.contains(&error));
        }
        for error in [
            "joint_window_continuation_rate",
            "joint_finite_operator_error",
        ] {
            assert!(missing_without_proof.contains(&error));
            assert!(!missing_with_proof.contains(&error));
        }
    }

    #[test]
    fn clear_prefix_requires_resolved_disposal_through_fixed_horizon() {
        let (artifact, mut posterior) = super::super::runtime_invariants::terminal_fixture();
        posterior.time = 0.0;
        let mut runtime = artifact.joint.as_ref().unwrap().clone();
        let risk = PathRiskContract {
            mandate: RiskMandate {
                capital_product_atoms: 10_000,
                protected_product_atoms: 8_000,
                maximum_loss_product_atoms: 2_000,
                max_absolute_quantity_atoms: 10,
                experiment_loss_product_atoms: 0,
                provenance: "path continuation invariant".into(),
                expires_ns: Some(1_000_000_000),
                quote_sides: Some(crate::risk::QuoteSides {
                    bid: true,
                    ask: true,
                }),
                max_gross_quantity_atoms: Some(10),
                max_holding_ns: Some(1_000_000_000),
                max_exposure_atom_ns: Some(5_000_000_000),
                exit_policy: Some("fixed disposal".into()),
            },
            time_origin_ns: 0,
            initial_cash_product_atoms: 10_000,
            money_decimals: 2,
            isolated_margin: None,
        };
        let contract = runtime.exit.as_ref().unwrap().clone();
        let risk_state = PathRiskState::new(
            &risk,
            PathRiskInitial {
                at_seconds: posterior.time,
                quantity_atoms: 0,
                wealth: PathInterval::point(100.0),
                holding_age_seconds: Some(PathInterval::point(0.0)),
                exposure_atom_seconds: Some(PathInterval::point(0.0)),
                margin_buffer: Some(PathInterval::point(20.0)),
            },
        )
        .unwrap();
        assert_eq!(risk_state.status(), crate::risk::PathRiskStatus::Clear);
        posterior.branches[0].path_risk = Some(risk_state);
        runtime.law.path_risk = Some(risk);
        let window = RootedWindowContract {
            seconds: 0.5,
            seed: posterior.clone(),
            value_rate_upper: None,
            minimum_review_seconds: 0.1,
            options: runtime.options.clone(),
        };
        let policy = WindowPolicy {
            artifact: &artifact,
            runtime: &runtime,
            contract: &contract,
            window: &window,
            end: runtime.options.end,
            bound: None,
        };
        let action = qvi::SparseActionValue {
            id: "wait".into(),
            value: 0.0,
            error: Some(0.0),
            lower: Some(0.0),
            upper: Some(0.0),
            policy_error: None,
            maximum_expected_reviews: 0.0,
            successors: vec![1],
        };
        let node = qvi::SparseNode {
            time: posterior.time,
            state: posterior,
            value: 0.0,
            error: Some(0.0),
            choice: None,
            actions: vec![],
            maximum_expected_reviews: 0.0,
            restricted: None,
        };
        let mut solution = qvi::SparseSolution {
            model_version: "path admission invariant".into(),
            start: node.time,
            end: contract.dispose_until,
            root: 0,
            nodes: vec![node.clone(), node],
        };
        assert_eq!(
            path_admissible(&policy, &solution, &action),
            PathAdmissibility::Unknown
        );

        let terminal = &mut solution.nodes[1];
        terminal.time = contract.dispose_until;
        terminal.state.time = terminal.time;
        terminal.state.branches[0]
            .path_risk
            .as_mut()
            .unwrap()
            .at_seconds = terminal.time;
        assert_eq!(
            path_admissible(&policy, &solution, &action),
            PathAdmissibility::Admissible
        );

        solution.nodes[1].state.branches[0]
            .path_risk
            .as_mut()
            .unwrap()
            .continuous_path_unknown = true;
        assert_eq!(
            path_admissible(&policy, &solution, &action),
            PathAdmissibility::Unknown
        );
    }
}
