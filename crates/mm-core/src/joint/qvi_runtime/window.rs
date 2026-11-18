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
//! the continuation is the enclosure (final design §4.2, §7: a truncated
//! window must end in a continue value of the same T/g with an error bound)
//!
//!   J_g(W, S) <= V(W, S) <= J_g(W, S) + U (T - W),
//!
//! where J_g(W, S) is the value of disposing by g from W (a policy admissible
//! at every W, so a lower bound) and U is a certified upper bound on the rate
//! at which any admissible continuation can add expected net wealth. Without a
//! certified U the enclosure is unknown: the window value is the lower bound
//! with error None, never a filled-in number. A risk-adding action is selectable
//! only when its lower bound exceeds the upper bound of the policy that adds
//! no risk (the same gate as the alpha path).
//!
//! The review plan δ is part of the action (final design §8.1, a = (u, δ)):
//! every wait flow is offered with δ = D / 2^k for k = 0, 1, ... while
//! δ >= `minimum_review_seconds` (D the release's maximum review), and the
//! Bellman maximum chooses among them. The next decision is the first of an
//! observation, δ and T. Review times off this set stay an explicit scope gap.
use super::*;
use std::cell::RefCell;
use std::time::Instant;

const REVIEW_TAG: &str = "@review:";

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

/// Per-decision instrumentation for the shared disposal-value subproblem
/// (roadmap P0-D). Metrics only: no behavior change yet. Recorded before any
/// pooling structure is chosen so the memo design is driven by real data.
#[derive(Debug, Clone)]
pub(crate) struct DisposalValueMetrics {
    /// Number of times `disposal_value` was entered during this decision.
    pub entries: u64,
    /// Number of entries whose state key matched a previously seen key
    /// within this decision (repeat-key count).
    pub repeat_keys: u64,
    /// Cumulative wall-clock time spent inside `disposal_value`.
    pub elapsed_ns: u64,
    /// Peak RSS observed at disposal_value entry (bytes); None when
    /// not measurable on this target.
    pub peak_rss_bytes: Option<usize>,
    /// State keys seen this decision (transient, not part of Default-derived
    /// reporting); used only to count repeat keys.
    pub seen_keys: std::collections::BTreeSet<Option<super::ExitKey>>,
}

impl Default for DisposalValueMetrics {
    fn default() -> Self {
        Self {
            entries: 0,
            repeat_keys: 0,
            elapsed_ns: 0,
            peak_rss_bytes: None,
            seen_keys: std::collections::BTreeSet::new(),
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
    /// Certified continuation upper bound (§14), when the model admits it.
    bound: Option<&'a super::continuation_bound::ContinuationBound>,
    /// P0-D metrics: disposal_value entry accounting for the current solve.
    disposal_metrics: RefCell<DisposalValueMetrics>,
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
    /// J_g(t, S): dispose by the fixed g from t, under the same K, until
    /// `dispose_until`. Its finite numerical error is the exit solver's.
    /// P0-D metrics are recorded on every entry (entries, repeat keys,
    /// timing, peak RSS); behavior is unchanged.
    fn disposal_value(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        let start = Instant::now();
        let key: Option<ExitKey> = self.kernel().state_key(time, state).ok();
        let is_repeat = self.disposal_metrics.borrow().seen_keys.contains(&key);
        let mut metrics = self.disposal_metrics.borrow_mut();
        metrics.entries += 1;
        if is_repeat {
            metrics.repeat_keys += 1;
        } else {
            metrics.seen_keys.insert(key.clone());
        }
        metrics.peak_rss_bytes = None; // not measurable without a source-backed probe
        drop(metrics);
        let options = qvi::SparseOptions {
            end: self.contract.dispose_until,
            ..self.contract.options.clone()
        };
        let exit = self.exit();
        let solved = qvi::solve_sparse(&exit, time, state, &options)?;
        let root = solved
            .nodes
            .get(solved.root)
            .ok_or("missing disposal root")?;
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        let mut metrics = self.disposal_metrics.borrow_mut();
        metrics.elapsed_ns = metrics.elapsed_ns.saturating_add(elapsed_ns);
        Ok(qvi::SparseTerminal {
            value: root.value,
            error: root.error,
        })
    }
}

impl qvi::SparseInformationModel for WindowPolicy<'_> {
    type State = JointPosterior;
    fn version(&self) -> Result<String> {
        controller::fingerprint(&(
            "joint-rooted-window-v1",
            self.artifact.time_origin_ns,
            self.artifact.joint_kernel_version(self.runtime)?,
            self.contract,
            self.window.seconds.to_bits(),
            self.window.value_rate_upper.map(f64::to_bits),
            self.window.minimum_review_seconds.to_bits(),
            "shared-full-restricted-v2",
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
            return qvi::SparseInformationModel::terminal(&self.exit(), time, state);
        }
        if time >= self.business_end() || time != self.end {
            return Err("rooted window terminal off its fixed window end".into());
        }
        let lower = self.disposal_value(time, state)?;
        let remaining = self.business_end() - time;
        if let (Some(bound), Some(error)) = (self.bound, lower.error)
            && let Some(upper) = bound.upper(state, self.contract.dispose_until - time)?
        {
            // [J_g − ε, max(Ū, J_g + ε)]: J_g is a feasible policy value
            // (lower), Ū bounds every admissible continuation (upper).
            let lo = lower.value - error;
            let hi = upper.max(lower.value + error);
            let value = 0.5 * (lo + hi);
            let width = (0.5 * (hi - lo)).next_up();
            if !value.is_finite() || !width.is_finite() {
                return Err("rooted window continuation enclosure overflow".into());
            }
            return Ok(qvi::SparseTerminal {
                value,
                error: Some(width),
            });
        }
        match (self.window.value_rate_upper, lower.error) {
            (Some(rate), Some(error)) if rate.is_finite() && rate >= 0.0 => {
                let width = rate * remaining;
                let value = lower.value + 0.5 * width;
                let error = 0.5 * width + error;
                if !value.is_finite() || !error.is_finite() {
                    return Err("rooted window continuation enclosure overflow".into());
                }
                Ok(qvi::SparseTerminal {
                    value,
                    error: Some(error),
                })
            }
            // No certified rate: only the disposal lower bound is known.
            _ => Ok(qvi::SparseTerminal {
                value: lower.value,
                error: None,
            }),
        }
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
        let Some(bound) = self.bound else {
            return Ok(None);
        };
        let horizon = self.contract.dispose_until - time;
        match (
            bound.upper(state, horizon)?,
            bound.absolute(state, horizon)?,
        ) {
            (Some(upper), Some(absolute)) => {
                let lower = -absolute;
                let value = 0.5 * (lower + upper);
                let error = (0.5 * (upper - lower)).next_up();
                Ok(
                    (value.is_finite() && error.is_finite()).then_some(qvi::SparseTerminal {
                        value,
                        error: Some(error),
                    }),
                )
            }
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

/// Server-accounting time range for request admission at decision time
/// (roadmap P0-C).
///
/// Derives a conservative server-time interval around the local clock from
/// the validated `/fapi/v1/time` authority proof. Both `wall_time_ns` and
/// `serverTime` were truncated to milliseconds, so each rounding interval is
/// added upward. Without a valid authority proof, server-window uncertainty
/// cannot be certified: return a degenerate zero-width range at the local
/// clock so `admits_sequence` produces zero headroom (fail closed) rather than pretend
/// uncertainty is zero.
fn server_accounting_time_range(state: &EngineState, now_ms: u64) -> Result<crate::request_budget::TimeRange> {
    // The /fapi/v1/time proof carries the authoritative conversion between
    // local wall time and server time. Each side's ms truncation contributes
    // up to 1 ms of rounding slack, added upward on both ends.
    if let Some(proof) = state.authority_sources.get("/fapi/v1/time")
        && proof.receive_ns <= state.clock_ns
        && proof.valid_until_ns.is_some_and(|until| state.clock_ns < until)
        && !state.authority_faults.contains_key("/fapi/v1/time")
        && let Some((wall_time_ns, clock_offset_ms)) = proof.wall_time_ns.zip(proof.clock_offset_ms)
    {
        let (lo_ms, hi_ms) = clock_offset_ms;
        // Server time at local wall = wall + (local − receive) + offset.
        // Rounding: wall truncated (≤1 ms), serverTime truncated (≤1 ms),
        // offset interval [lo_ms, hi_ms]. Widen both ends upward.
        let local_offset_ms = i128::from(state.clock_ns / 1_000_000)
            .checked_sub(i128::from(proof.receive_ns / 1_000_000))
            .unwrap_or(0);
        let lower_ms = (i128::from(wall_time_ns / 1_000_000)
            + local_offset_ms
            + i128::from(lo_ms)
            - 1
            - 1)
            .max(0) as u64;
        let upper_ms = (i128::from(wall_time_ns / 1_000_000)
            + local_offset_ms
            + i128::from(hi_ms)
            + 1
            + 1) as u64;
        let range = crate::request_budget::TimeRange {
            lower_ms,
            upper_ms,
        };
        if range.lower_ms > range.upper_ms {
            return Ok(crate::request_budget::TimeRange {
                lower_ms: now_ms,
                upper_ms: now_ms,
            });
        }
        return Ok(range);
    }
    // No certified authority proof: fail closed at zero width.
    Ok(crate::request_budget::TimeRange {
        lower_ms: now_ms,
        upper_ms: now_ms,
    })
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
/// Whether the no-new-risk value is exactly zero (§16): the posterior is
/// resolved (every branch flat: no inventory, order, command, claim or
/// unresolved notification), the release has the §14 structure (only own
/// fills and reductions move wealth), and every mode reachable from it by a
/// non-risk-adding action or any event is flat, with zero terminal, event,
/// rate and intervention wealth. Then every no-new-risk policy, including g
/// after T, keeps incremental wealth at 0, so V_safe(S) = 0 exactly.
fn no_new_risk_value_is_zero(
    artifact: &Artifact,
    runtime: &JointRuntime,
    policy: &WindowPolicy<'_>,
    posterior: &JointPosterior,
) -> Result<bool> {
    use super::super::parametric::SideState;
    if policy.bound.is_none() || !policy.exit().resolved(posterior)? {
        return Ok(false);
    }
    let zero = |a: &super::super::belief_qvi::Affine| {
        a.intercept == 0.0 && a.nonlinear.is_empty() && a.coefficients.iter().all(|v| *v == 0.0)
    };
    let mut queue: Vec<usize> = std::iter::once(posterior.known_mode)
        .chain(posterior.branches.iter().map(|b| b.state.mode))
        .collect();
    let mut seen = std::collections::BTreeSet::new();
    while let Some(m) = queue.pop() {
        if !seen.insert(m) {
            continue;
        }
        let catalog = runtime.law.catalog.get(m).ok_or(qvi::OUTSIDE_SUPPORT)?;
        if catalog.inventory_lots != 0
            || !catalog.commands.is_empty()
            || !catalog.sides.iter().all(|(_, s)| matches!(s, SideState::Empty))
        {
            return Ok(false);
        }
        let mode = artifact.model.modes.get(m).ok_or(qvi::OUTSIDE_SUPPORT)?;
        if !mode.terminal.iter().all(zero)
            || mode
                .resolved_boundary
                .as_ref()
                .is_some_and(|b| !b.iter().all(zero))
        {
            return Ok(false);
        }
        for flow in &mode.flows {
            if artifact.adds_risk_offline(m, &flow.id)? {
                continue;
            }
            if !flow.wealth_rate.iter().all(zero) || !flow.hidden_wealth.iter().flatten().all(zero)
            {
                return Ok(false);
            }
            let observations = flow
                .observations
                .iter()
                .chain(flow.scheduled.iter().flat_map(|s| s.observations.iter()));
            for observation in observations {
                if !observation.wealth.iter().flatten().all(zero) {
                    return Ok(false);
                }
                queue.push(observation.reset.mode);
            }
        }
        for intervention in &mode.interventions {
            if artifact.adds_risk_offline(m, &intervention.id)? {
                continue;
            }
            if !zero(&intervention.wealth) {
                return Ok(false);
            }
            queue.push(intervention.reset.mode);
        }
    }
    Ok(true)
}
/// Exact Core admission of a root action's template at decision time: every
/// command with its own kind's cost vector and purpose, in template order,
/// on a clone of the actual ledger (#187). Missing cost kinds refuse.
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
        return true;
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

/// Three-valued path-risk admission for a risk-adding root action
/// (final design §6.5, roadmap P0-A).
///
/// Every node the solved policy reaches after it, with every branch of
/// positive mass, must carry path resources with no boundary hit and no
/// unknown crossing, margin or continuous-path latch. Without a path-risk
/// certificate covering the fixed T and g the risk is unknown and the action
/// is not admitted. Absence of successors/choice is never treated as Clear.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PathAdmissibility {
    /// Every positive-mass branch carries a Clear path-risk certificate to
    /// the fixed T/g under the same kernel.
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
    runtime: &JointRuntime,
    solution: &qvi::SparseSolution<JointPosterior>,
    action: &qvi::SparseActionValue,
) -> PathAdmissibility {
    let Some(_path_risk) = &runtime.law.path_risk else {
        return PathAdmissibility::Unknown;
    };
    let mut stack: Vec<usize> = action.successors.clone();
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
        if let Some(choice) = &node.choice
            && let Some(next) = node.actions.iter().find(|a| &a.id == choice)
        {
            stack.extend(next.successors.iter().copied());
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
) -> Result<(qvi::Decision, String)> {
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
    let policy = WindowPolicy {
        artifact,
        runtime,
        contract,
        window,
        end,
        bound,
        disposal_metrics: RefCell::new(DisposalValueMetrics::default()),
    };
    // One graph: every action's value and the no-new-risk policy's value are
    // accumulated on the same successors and terminal subproblems (#110).
    // Actual request headroom (the real multi-window ledger, protection
    // reserve and throttle): a risk-adding root action needing more new or
    // amended orders than it admits is not executable now.
    //
    // P0-C: server-accounting time range from a validated authority source.
    // The zero-width TimeRange{clock_ns, clock_ns} does not prove server-window
    // uncertainty is zero. Use the /fapi/v1 time proof: server time at the
    // local clock equals wall_time + (clock − receive_ns) + clock_offset_ms,
    // and both wall and serverTime were truncated to ms, so a conservative
    // range widens by the rounding slack. With no valid authority proof the
    // range cannot be certified, so fail closed (zero headroom) rather than
    // pretend server uncertainty is zero.
    let now_ms = state.clock_ns / 1_000_000;
    let now = server_accounting_time_range(state, now_ms)?;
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
    let headroom = if state.requests.command_costs.contains_key("place")
        && state.requests.command_costs.contains_key("amend")
        && state.requests.command_costs.contains_key("cancel")
    {
        state.requests.budget.admissible_count(&unit, now)?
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
    let safe_root = root
        .restricted
        .clone()
        .ok_or("rooted window has no no-new-risk policy at the root")?;
    // Certified operator enclosure (MATHEMATICAL_ACCEPTANCE §15, coarsest
    // cover): every exact Q(S, a) lies in [r − Ū_abs(S'), r + Ū(S')] for an
    // intervention with deterministic successor S', and in [−Ū_abs(S), Ū(S)]
    // for a wait; the no-new-risk value is at most Ū(S). Cell refinement is
    // not attempted: at this model's price diffusion widths a recursive cell
    // cover to the window end exceeds every compute budget.
    let horizon = contract.dispose_until - time;
    let mut certified_q: std::collections::BTreeMap<String, (Option<f64>, Option<f64>)> =
        std::collections::BTreeMap::new();
    let mut certified_safe_upper = None;
    let state_bounds = match bound {
        Some(bound) => match (
            bound.upper(posterior, horizon)?,
            bound.absolute(posterior, horizon)?,
        ) {
            (Some(u), Some(a)) => Some((u, a)),
            _ => None,
        },
        None => None,
    };
    if let Some((state_upper, _)) = state_bounds {
        certified_safe_upper = Some(state_upper);
    }
    let kernel = artifact.joint_kernel(runtime);
    for action in &root.actions {
        let (base, _) = split_review(&action.id)?;
        let interval = if mode_is_flow(artifact, posterior.known_mode, base)? {
            state_bounds.map(|(upper, absolute)| (Some(-absolute), Some(upper)))
        } else {
            let step = kernel.selected_action(time, horizon, posterior, base)?;
            match step.outcomes.as_slice() {
                [outcome] => {
                    let (mut lower, mut upper) = (None, None);
                    if let Some(bound) = bound
                        && let (Some(u), Some(a)) = (
                            bound.upper(&outcome.state, horizon)?,
                            bound.absolute(&outcome.state, horizon)?,
                        )
                    {
                        lower = Some((outcome.reward - a).next_down());
                        upper = Some((outcome.reward + u).next_up());
                    }
                    // No immediate-disposal lower bound here (roadmap P0-B):
                    // Q*(S,a) >= r + J_g(S') bounds the optimum, but after
                    // the gate admits a the executed continuation is this
                    // solver's policy, not g at once, and g before T is not
                    // shown to be authorized. Only bounds valid for every
                    // admissible policy may gate new risk.
                    (lower.is_some() || upper.is_some()).then_some((lower, upper))
                }
                _ => None,
            }
        };
        if let Some(interval) = interval {
            certified_q.insert(action.id.clone(), interval);
        }
    }
    let certified_lower = |action: &qvi::SparseActionValue| {
        let operator = certified_q.get(&action.id).and_then(|c| c.0);
        match (action.lower, operator) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
    };
    let certified_upper = |action: &qvi::SparseActionValue| {
        let operator = certified_q.get(&action.id).and_then(|c| c.1);
        match (action.upper, operator) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    };
    let operator_certified = root
        .actions
        .iter()
        .all(|a| certified_q.get(&a.id).is_some_and(|c| c.0.is_some() && c.1.is_some()));
    let unidentified = artifact.has_unknown_value_error()
        || !operator_certified && (root.error.is_none() || safe_root.error.is_none());
    // Exact no-new-risk value at a resolved flat state (MATHEMATICAL_ACCEPTANCE
    // §16): no admissible no-new-risk policy can move wealth, so V_safe = 0.
    let safe_zero = no_new_risk_value_is_zero(artifact, runtime, &policy, posterior)?;
    let safe_upper = [
        safe_root.error.map(|e| safe_root.value + e),
        certified_safe_upper,
        safe_zero.then_some(0.0),
    ]
    .into_iter()
    .flatten()
    .min_by(f64::total_cmp);
    let mut eligible = Vec::new();
    for action in &root.actions {
        let risky =
            artifact.adds_risk_offline(posterior.known_mode, split_review(&action.id)?.0)?;
        if !risky
            || certified_lower(action)
                .zip(safe_upper)
                .is_some_and(|(lower, upper)| lower > upper)
                && path_admissible(runtime, &full, action) == PathAdmissibility::Admissible
                && root_requests_admitted(
                    artifact,
                    &state.requests,
                    posterior.known_mode,
                    split_review(&action.id)?.0,
                    now,
                )
        {
            eligible.push(action);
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
        .ok_or("no legal joint action in the rooted window")?;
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
    if Artifact::adds_risk(&plan)
        != artifact.adds_risk_offline(posterior.known_mode, chosen_base)?
    {
        return Err("joint action risk differs from its executable command".into());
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
    let rounded_advantage = chosen.value - safe_root.value;
    let advantage = (chosen.id != artifact.baseline_action).then_some(rounded_advantage);
    let epsilon_a = match (chosen.lower, chosen.upper, safe_root.error) {
        (Some(lower), Some(upper), Some(safe_error)) => {
            use qvi::cell_enclosure::Interval;
            let difference = Interval { lower, upper }.sub(Interval {
                lower: safe_root.value - safe_error,
                upper: safe_root.value + safe_error,
            })?;
            let distance = Interval::point(rounded_advantage).sub(difference)?;
            Some(distance.lower.abs().max(distance.upper.abs()))
        }
        _ => None,
    };
    if advantage.is_some_and(|v| !v.is_finite()) || epsilon_a.is_some_and(|v| !v.is_finite()) {
        return Err("rooted window paired action bound overflow".into());
    }
    // The chosen review plan δ; after an intervention, the review plan the
    // window policy takes at the post-intervention state.
    let kernel = artifact.joint_kernel(runtime);
    let plans = review_plans(kernel.maximum_review_seconds, window.minimum_review_seconds)?;
    let review_of = |k: Option<usize>| -> Result<f64> {
        let remaining = business_end - time;
        match k {
            None => kernel.review_duration(posterior, remaining),
            Some(k) => plans
                .get(k - 1)
                .map(|review| review.min(remaining))
                .ok_or_else(|| "review action index outside the release review plans".into()),
        }
    };
    let review = if chosen_review.is_some() || matches!(choice, qvi::Choice::Wait(_)) {
        review_of(chosen_review)?
    } else {
        let mut action = chosen;
        let mut planned = None;
        for _ in 0..full.nodes.len() {
            let Some(successor) = action.successors.first().and_then(|i| full.nodes.get(*i)) else {
                break;
            };
            let Some(best) = successor
                .actions
                .iter()
                .max_by(|a, b| a.value.total_cmp(&b.value))
            else {
                break;
            };
            if is_flow(&best.id)? {
                planned = Some(split_review(&best.id)?.1);
                break;
            }
            action = best;
        }
        review_of(planned.flatten())?
    };
    let next_review = time + review;
    if !next_review.is_finite() || next_review <= time {
        return Err("joint review does not advance physical time".into());
    }
    let hash = controller::fingerprint(&(
        &full.model_version,
        time.to_bits(),
        &root.actions,
        safe_root.value.to_bits(),
        safe_root.error.map(f64::to_bits),
    ))?;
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
        certified_lower(chosen),
        vec![
            format!(
                "fixed-T Bellman solved from the live joint posterior over [t, min(t + {} s, T)]; same K, same disposal g after T",
                window.seconds
            ),
            match (&certified, window.value_rate_upper) {
                (Ok(_), _) => "window-end continuation enclosed by the disposal value J_g and the certified bound Ū (MATHEMATICAL_ACCEPTANCE §14)".into(),
                (Err(_), Some(_)) => "window-end continuation enclosed by disposal value and a certified value-rate bound".into(),
                (Err(reason), None) => format!("window-end continuation is the disposal lower bound only; upper unknown: {reason}"),
            },
            if bound.is_some() {
                "out-of-candidate actions inside the execution templates: their Q is bounded by the certified Ū(S, D − t), derived from the templates' price offsets and lot coefficients (branch-and-bound root, one group); template_scope_upper = max(Ū − L_best, 0). Lawful prices, quantities and levels outside the templates have no bound: scope_gap stays unknown".into()
            } else {
                "supplied price offsets, quantities, levels and management combinations have no verified full lawful-action cover or omitted-action Q upper bound".into()
            },
            format!(
                "pairwise coupling (§16): the no-new-risk value is exactly 0 at a resolved flat state ({}); the immediate-disposal bound r + J_g(S') − ε_g is not used to gate (it bounds Q*, not the executed continuation, and early g is not shown authorized); a held flow (Keep) has no coupled lower bound until the certified first-arrival operator exists",
                if safe_zero { "applied here" } else { "not applicable here" }
            ),
            format!(
                "request headroom: each root action's commands are admitted exactly by the actual ledger at decision time (per-kind place/amend/cancel/reduce cost vectors and purposes); the window's request axis starts at {headroom} units of the per-dimension maximum place/amend/cancel/reduce cost vector and every command consumes one, a conservative count; refill inside the window is not credited, so later sends remain subject to the Core's admission"
            ),
            format!(
            "review plan chosen by the Bellman maximum among D/2^k >= {} s (D the maximum review); other lawful review times remain outside the evaluated scope",
            window.minimum_review_seconds
        ),
        ],
    )?;
    // Branch-and-bound root over the template action set: Ū bounds every
    // policy whose commands stay inside the execution templates, from the
    // live posterior to the disposal end. Not the full lawful set (#172).
    if let Some(bound) = bound
        && let Some(upper) = bound.upper(posterior, contract.dispose_until - time)?
    {
        error_report.bound_template_scope(upper)?;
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
            epsilon_a,
            error_report,
            residual: None,
            unidentified,
        },
        hash,
    ))
}
