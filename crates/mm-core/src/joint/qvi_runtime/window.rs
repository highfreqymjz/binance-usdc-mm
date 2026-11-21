//! Fixed-T Bellman window rooted at the live joint posterior (#107 item 1).
//!
//! A release seed graph cannot cover live prices, Hawkes memory, and resources.
//! On the closed command-free finite domain, compare the same-K stopped rows
//! with a residual envelope through the absolute T and fixed disposal g.
//! Outside this domain the diagnostic window starts at the live posterior and
//! ends at W = min(t + seconds, T). At W < T it requires a verified same-T/g
//! continuation at the cut. Shadow compares executable templates on a
//! common restricted suffix under the released venue law.
//!
//! The review plan δ is part of the action (final design §8.1, a = (u, δ)):
//! every wait flow is offered with δ = D / 2^k for k = 0, 1, ... while
//! δ >= `minimum_review_seconds` (D the release's maximum review), and the
//! Bellman maximum chooses among them. The next decision is the first of an
//! observation, δ and T. Review times off this set stay an explicit scope gap.
use super::*;
use std::collections::BTreeMap;

const REVIEW_TAG: &str = "@review:";
const PAIRED_POLICY_VERSION: &str = "joint-fixed-T-paired-frozen-forecast-v7";
pub(super) const ONLINE_POLICY_VERSION: &str = "joint-online-fixed-T-residual-or-window-v46";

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
pub(super) fn split_review(id: &str) -> Result<(&str, Option<usize>)> {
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

/// Review interval committed for the released wait action at this root.
pub(super) fn released_review(
    kernel: &JointKernel<'_>,
    root: &JointPosterior,
    remaining: f64,
    minimum: f64,
    index: Option<usize>,
) -> Result<f64> {
    match index {
        None => kernel.review_duration(root, remaining),
        Some(k) => review_plans(kernel.maximum_review_seconds, minimum)?
            .get(k.checked_sub(1).ok_or("invalid root review index")?)
            .copied()
            .filter(|review| *review < remaining)
            .ok_or_else(|| "review action index outside the modeled root review plans".into()),
    }
}

/// Counterfactual dispatch at the review boundary. The release's venue
/// activation and delivery laws run after this local phase change. The
/// delay between the decision and actual attempt is a calibration term.
pub(super) fn ready_attempts(artifact: &Artifact, runtime: &JointRuntime, mut state: JointPosterior, mut attempted: impl FnMut(&super::super::belief_qvi::JointCommandIdentity)) -> Result<JointPosterior> {
    use crate::engine::CommandStatus;
    let identities: Vec<_> = state.known_commands.iter().map(|c| c.identity.clone()).collect();
    for identity in identities {
        let catalog = &runtime.law.catalog[state.known_mode];
        let index = state.known_commands.iter().position(|c| c.identity == identity)
            .ok_or("forecast command identity disappeared")?;
        let command = &catalog.commands[index];
        if command.status == CommandStatus::Waiting && command.after_ack.is_empty() {
            state = artifact.model.joint_local_execution(
                &runtime.law, &state, &identity, CommandStatus::Prepared,
            )?;
        } else if command.status != CommandStatus::Prepared {
            continue;
        }
        state = artifact.model.joint_local_execution(
            &runtime.law, &state, &identity, CommandStatus::Attempted,
        )?;
        attempted(&identity);
    }
    Ok(state)
}

pub(super) fn withdraw_unsent_maker(
    artifact: &Artifact,
    runtime: &JointRuntime,
    mut state: JointPosterior,
    retained: impl Fn(&super::super::belief_qvi::JointCommandIdentity) -> bool,
    mut withdrawn: impl FnMut(&super::super::belief_qvi::JointCommandIdentity),
) -> Result<JointPosterior> {
    use crate::engine::CommandStatus;
    use super::super::parametric::CatalogCommandAction;
    loop {
        let mode = &runtime.law.catalog[state.known_mode];
        let Some(index) = mode.commands.iter().enumerate().position(|(index, command)| {
            matches!(command.status, CommandStatus::Prepared | CommandStatus::Waiting)
                && matches!(command.action,
                    CatalogCommandAction::Post { .. } | CatalogCommandAction::Amend { .. })
                && !retained(&state.known_commands[index].identity)
        }) else { return Ok(state) };
        let identity = &state.known_commands[index].identity;
        withdrawn(identity);
        state = artifact.model.joint_local_execution(
            &runtime.law, &state, identity, CommandStatus::Abandoned,
        )?;
    }
}

#[derive(Default)]
enum ContinuationBudget {
    #[default]
    Available,
    Spent,
    Valued {
        key: ExitKey,
        value: qvi::SparseTerminal,
        represented_risk: Option<Interval>,
    },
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
    /// A single first-arrival row at the post-attempt decision clock.
    forced_review: Option<(&'a str, f64)>,
    track_inventory: bool,
    paired: bool,
    continuation_budget: std::cell::RefCell<ContinuationBudget>,
    root_omissions: std::cell::RefCell<Vec<String>>,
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
    fn at_root(&self, time: f64, state: &JointPosterior) -> Result<bool> {
        Ok(!self.scope.bindings.is_empty() && time.to_bits() == self.root.0 && state.known_mode == self.scope.source_mode
            && self.kernel().state_key(time, state)? == self.root)
    }

    fn shadow_row(
        &self, time: f64, remaining: f64, state: &JointPosterior, id: &str,
        flow: bool, root: bool, review: f64,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        let kernel = self.kernel();
        let next = if flow {
            state.clone()
        } else {
            let impulse = if root {
                let bound = self.scope.binding(state.known_mode, id)?.successor.as_ref()
                    .ok_or("root command lacks Core successor")?;
                JointKernel::intervention_action(state, id, bound.clone())
            } else {
                kernel.selected_action(time, remaining, state, id)?
            };
            let [outcome]: [_; 1] = impulse.outcomes.try_into()
                .map_err(|_| "forecast requires one command reset")?;
            if outcome.duration != 0.0 || outcome.probability != 1.0 {
                return Err("forecast requires an instantaneous deterministic command reset".into());
            }
            outcome.state
        };
        let exit_policy = self.exit();
        let held = if flow {
            id
        } else if time >= self.business_end() {
            exit_policy.held_flow(&next)?
        } else {
            &self.artifact.baseline_action
        };
        // A new decision does not transfer dispatch rights from the previous
        // feedback plan. Withdraw unsent Maker intents, keeping physical claims
        // from already-attempted commands in the joint state.
        let next = withdraw_unsent_maker(self.artifact, self.runtime, next, |identity| {
            root && !state.known_commands.iter().any(|old| &old.identity == identity)
        }, |_| {})?;
        let next = ready_attempts(self.artifact, self.runtime, next, |_| {})?;
        let mut row = kernel.selected_review(time, remaining, &next, held, review)?;
        row.id = id.into();
        // The successor carries command, fill and mark wealth. Price it once
        // at the leaves, including its arithmetic enclosure. Zero here refers
        // only to the represented row's immediate Bellman reward. Mesh and
        // live feedback discrepancies still need separate calibration.
        for outcome in &mut row.outcomes {
            outcome.reward = 0.0;
        }
        row.local_error = Some(0.0);
        Ok(row)
    }

    fn shadow_actions(
        &self, time: f64, remaining: f64, state: &JointPosterior, root: bool, reviews: &[f64],
    ) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        let mode = &self.artifact.model.modes[state.known_mode];
        let kernel = self.kernel();
        let mut menu = Vec::new();
        if root {
            for id in &self.scope.order {
                let binding = self.scope.binding(state.known_mode, id)?;
                menu.push((binding.successor.is_none(), id.as_str()));
            }
        } else {
            menu.extend(mode.flows.iter().map(|flow| (true, flow.id.as_str())));
            for command in &mode.interventions {
                if !self.artifact.adds_risk_offline(state.known_mode, &command.id)?
                    && kernel.supports_action(state, &command.id)?
                {
                    menu.push((false, command.id.as_str()));
                }
            }
            menu.sort_unstable_by_key(|&(flow, id)| (!flow, id != self.artifact.baseline_action, id));
        }
        let safe_count = if root {
            menu.iter().take_while(|(_, id)| {
                !Artifact::adds_risk(&self.scope.bindings[*id].plan)
            }).count()
        } else {
            menu.len()
        };
        if root {
            // Preserve protective command rows when the root action or graph
            // budget is exhausted before the rest of the menu is visited.
            menu[..safe_count].sort_by_key(|&(flow, _)| flow);
        }
        let mut candidates = Vec::new();
        for (k, review) in std::iter::once(kernel.maximum_review_seconds)
            .chain(reviews.iter().copied()).enumerate()
        {
            if k != 0 && review >= remaining {
                continue;
            }
            candidates.extend((0..menu.len()).map(|index| (index, k, review)));
        }
        if root {
            // Keep the executable no-new-risk rows first. Then interleave
            // new price/lot candidates with shorter reviews so one axis
            // cannot consume the entire remaining budget.
            candidates.sort_unstable_by_key(|&(index, k, _)| {
                let primary_safe = k == 0 && index < safe_count;
                let rank = if index < safe_count { index } else { index - safe_count };
                (!primary_safe, rank + k, k, index)
            });
        }
        let mut rows = Vec::new();
        for (index, k, review) in candidates {
            let (flow, id) = menu[index];
            let key = if k == 0 { id.to_owned() } else { format!("{id}{REVIEW_TAG}{k}") };
            let row = if rows.len() >= self.window.options.maximum_actions {
                if !root {
                    // The modeled suffix cannot be silently truncated.
                    return Err(qvi::COMPUTE_DEADLINE.into());
                }
                Err(qvi::COMPUTE_DEADLINE.into())
            } else {
                self.shadow_row(time, remaining, state, id, flow, root, review).and_then(|row| {
                    if row.outcomes.len() > self.window.options.maximum_outcomes {
                        Err(qvi::COMPUTE_DEADLINE.into())
                    } else { Ok(row) }
                })
            };
            match row {
                Ok(mut row) => {
                    row.id = key;
                    rows.push(row);
                }
                Err(reason) if root => self.root_omissions.borrow_mut().push(format!("{key}: {reason}")),
                Err(reason) => return Err(reason),
            }
        }
        if rows.is_empty() {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        Ok(rows)
    }

    fn business_end(&self) -> f64 {
        self.runtime.options.end
    }

    fn value_leaf(&self, state: &JointPosterior, suffix: qvi::SparseTerminal) -> Result<qvi::SparseTerminal> {
        if !self.paired {
            return Ok(suffix);
        }
        let accrued = super::super::wealth::represented_wealth(state.branches.iter())?;
        let Some(error) = suffix.error else {
            let value = super::super::belief_qvi::joint_wealth(state) + suffix.value;
            return if value.is_finite() {
                Ok(qvi::SparseTerminal { value, error: None })
            } else {
                Err("nonfinite represented liquidation wealth".into())
            };
        };
        let final_wealth = Interval::point(suffix.value)
            .add(Interval { lower: -error, upper: error })?
            .add(accrued)?;
        enclosed_leaf(final_wealth.lower, final_wealth.upper)
            .ok_or_else(|| "nonfinite represented liquidation wealth enclosure".into())
    }

    /// Give one cut a separate solve under the released continuation budget.
    /// Cache its value and risk together across root-row rollback.
    fn continuation_cut(&self, state: &JointPosterior) -> Result<Option<qvi::SparseTerminal>> {
        let key = self.state_key(state.time, state)?;
        match &*self.continuation_budget.borrow() {
            ContinuationBudget::Valued { key: cached, value, .. } if cached == &key => {
                return Ok(Some(value.clone()));
            }
            ContinuationBudget::Available => {}
            _ => return Ok(None),
        }
        self.continuation_budget.replace(ContinuationBudget::Spent);
        let graph = match qvi::solve_sparse(&PairedContinuation(self), state.time, state, &self.contract.options) {
            Ok(graph) => graph,
            Err(reason) if qvi::compute_deadline(&reason)
                || qvi::outside_value_support(&reason)
                || reason == EXIT_TAIL_SCOPE => return Ok(None),
            Err(reason) => return Err(reason),
        };
        let root = &graph.nodes[graph.root];
        let Some(error) = root.error else { return Ok(None) };
        let value = qvi::SparseTerminal { value: root.value, error: Some(error) };
        let represented_risk = if self.track_inventory {
            match represented_root_risk(self, &graph) {
                Ok(risk) => root.choice.as_ref().and_then(|id| risk.get(id)).copied(),
                Err(reason) => {
                    self.root_omissions.borrow_mut().push(format!("represented continuation risk: {reason}"));
                    None
                }
            }
        } else {
            None
        };
        self.continuation_budget.replace(ContinuationBudget::Valued {
            key,
            value: value.clone(),
            represented_risk,
        });
        Ok(Some(value))
    }

    fn modeled_disposal_row(
        &self,
        time: f64,
        remaining: f64,
        state: &JointPosterior,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        let state = withdraw_unsent_maker(self.artifact, self.runtime, state.clone(), |_| false, |_| {})?;
        let rule = self.contract.rules.iter().find(|rule| rule.mode == state.known_mode)
            .ok_or("fixed exit policy lacks observed execution mode")?;
        self.exit().check_action(&state, &rule.action_id)?;
        let flow = self.artifact.model.modes[state.known_mode].flows.iter()
            .any(|flow| flow.id == rule.action_id);
        self.shadow_row(time, remaining, &state, &rule.action_id, flow, false,
            self.kernel().maximum_review_seconds)
    }
}

/// The same no-new-risk feedback before T and fixed g after T, with no
/// recursive continuation solve. Outstanding claims stay in the posterior.
struct PairedContinuation<'a, 'b>(&'a WindowPolicy<'b>);

impl qvi::SparseInformationModel for PairedContinuation<'_, '_> {
    type State = JointPosterior;

    fn version(&self) -> Result<String> {
        controller::fingerprint(&(self.0.version()?, "paired-continuation-v1"))
    }

    fn state_key(&self, time: f64, state: &JointPosterior) -> Result<ExitKey> {
        self.0.state_key(time, state)
    }

    fn validate_state(&self, time: f64, state: &JointPosterior) -> Result<()> {
        self.0.validate_state(time, state)
    }

    fn stopped(&self, time: f64, state: &JointPosterior) -> Result<bool> {
        self.0.stopped(time, state)
    }

    fn terminal(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        self.0.terminal(time, state)
    }

    fn actions(&self, time: f64, remaining: f64, state: &JointPosterior) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        self.0.actions(time, remaining, state)
    }

    fn budget_leaf(&self, time: f64, state: &JointPosterior) -> Result<Option<qvi::SparseTerminal>> {
        let suffix = if time < self.0.business_end() {
            continuation_bound::paired_flat_leaf(&self.0.exit(), state)?
        } else {
            continuation_bound::disposal_leaf(&self.0.exit(), time, state)?
        };
        suffix.map(|leaf| self.0.value_leaf(state, leaf)).transpose()
    }

    fn intervention_rank(&self, state: &JointPosterior) -> Result<u64> {
        self.0.intervention_rank(state)
    }

    fn restricted_allows(&self, time: f64, state: &JointPosterior, action: &str) -> Result<Option<bool>> {
        self.0.restricted_allows(time, state, action)
    }

    fn retain_edge_weights(&self) -> bool {
        self.0.track_inventory
    }
}

impl qvi::SparseInformationModel for WindowPolicy<'_> {
    type State = JointPosterior;
    fn version(&self) -> Result<String> {
        let version = controller::fingerprint(&(
            "joint-rooted-window-v17",
            self.artifact.time_origin_ns,
            self.artifact.joint_kernel_version(self.runtime)?,
            self.contract,
            self.window.seconds.to_bits(),
            self.window.minimum_review_seconds.to_bits(),
            if self.paired { PAIRED_POLICY_VERSION } else { "shared-full-restricted-v2" },
            self.end.to_bits(),
            self.scope.source_mode,
            &self.root,
            &self.scope.bindings,
            &self.scope.omissions,
        ))?;
        match self.forced_review {
            Some((flow, duration)) => controller::fingerprint(&(version, "forced-first-arrival-v1", flow, duration.to_bits())),
            None => Ok(version),
        }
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
            return self.value_leaf(state, self.exit().terminal(time, state)?);
        }
        if time >= self.contract.dispose_until {
            return self.value_leaf(state, qvi::SparseInformationModel::terminal(&self.exit(), time, state)?);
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
        if let Some((flow, duration)) = self.forced_review.filter(|_| time.to_bits() == self.root.0) {
            let row = self.kernel().selected_action(time, duration, state, flow)?;
            return Ok(vec![row]);
        }
        if time >= self.business_end() {
            let actions = if self.paired {
                vec![self.modeled_disposal_row(time, remaining, state)?]
            } else {
                self.exit().actions(time, remaining, state)?
            };
            return Ok(actions);
        }
        // Keep the originally offered review at W on the extended graph.
        let cut = if time < self.end { self.end } else { self.business_end() };
        let remaining = remaining.min(cut - time);
        let kernel = self.kernel();
        let mode = self
            .artifact
            .model
            .modes
            .get(state.known_mode)
            .ok_or(qvi::OUTSIDE_SUPPORT)?;
        let at_root = self.at_root(time, state)?;
        let reviews = review_plans(
            kernel.maximum_review_seconds,
            self.window.minimum_review_seconds,
        )?;
        let headroom = request_axis(self.artifact)
            .map(|axis| state.known_coordinates.get(axis).copied().ok_or(qvi::OUTSIDE_SUPPORT))
            .transpose()?;
        if self.paired {
            return self.shadow_actions(time, remaining, state, at_root, &reviews);
        }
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
            if self.artifact.adds_risk_offline(state.known_mode, id)? {
                continue;
            }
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

    fn refine_root_order(
        &self,
        valued: &[qvi::SparseActionValue],
        remaining: &mut [qvi::SparseAction<JointPosterior>],
    ) -> Result<bool> {
        use super::super::control::Action;
        if !self.paired {
            return Ok(false);
        }
        let plan = |id: &str| -> Result<&Plan> {
            self.scope.plan(self.scope.source_mode, split_review(id)?.0)
        };
        let quote = |plan: &Plan| {
            let mut quotes = plan.commands.iter().filter_map(|command| match &command.action {
                Action::Post { side, price, lots, .. } => Some((*side, None, *price, *lots)),
                Action::Amend { key, price, total_lots, .. } => {
                    Some((0, Some((key.id, key.generation)), *price, *total_lots))
                }
                _ => None,
            });
            let first = quotes.next()?;
            quotes.next().is_none().then_some(first)
        };
        let Some(last) = valued.last() else { return Ok(false) };
        let selected_plan = plan(&last.id)?;
        let Some((side, order, price, lots)) = quote(selected_plan) else { return Ok(false) };
        let Some(lower) = last.restricted.as_ref().map(|row| row.bounds()).transpose()?.flatten()
            .map(|bound| bound.lower) else { return Ok(false) };
        let mut reference_upper: Option<f64> = None;
        for row in valued {
            if Artifact::adds_risk(plan(&row.id)?) {
                continue;
            }
            let Some(bound) = row.restricted.as_ref().map(|row| row.bounds()).transpose()?.flatten()
                else { return Ok(false) };
            reference_upper = Some(reference_upper.map_or(bound.upper, |upper| upper.max(bound.upper)));
        }
        if reference_upper.is_none_or(|upper| lower <= upper) {
            return Ok(false);
        }
        // Keep all protection rows in place. Promote a neighboring quantity
        // or price into the first remaining Maker slot. This is only a budget
        // ordering heuristic, so every unvisited row keeps its unknown bound.
        let mut first_maker = None;
        let mut nearest = None;
        let review = split_review(&last.id)?.1.unwrap_or(0);
        for (index, row) in remaining.iter().enumerate() {
            let candidate = plan(&row.id)?;
            if !Artifact::adds_risk(candidate) {
                continue;
            }
            first_maker.get_or_insert(index);
            if candidate.commands.len() != selected_plan.commands.len() {
                continue;
            }
            let Some((other_side, other_order, other_price, other_lots)) = quote(candidate)
                else { continue };
            if (side, order) != (other_side, other_order) || (price, lots) == (other_price, other_lots) {
                continue;
            }
            let distance = (
                price.abs_diff(other_price), lots.abs_diff(other_lots),
                review.abs_diff(split_review(&row.id)?.1.unwrap_or(0)), index,
            );
            if nearest.is_none_or(|best| distance < best) {
                nearest = Some(distance);
            }
        }
        if let (Some(first), Some((_, _, _, neighbor))) = (first_maker, nearest) {
            remaining.swap(first, neighbor);
            return Ok(true);
        }
        Ok(false)
    }

    fn retain_edge_weights(&self) -> bool {
        self.track_inventory
    }

    fn omit_root_action(&self, id: &str, reason: &str) -> bool {
        if self.paired {
            self.root_omissions.borrow_mut().push(format!("{id}: {reason}"));
        }
        self.paired
    }

    fn budget_leaf(
        &self,
        time: f64,
        state: &JointPosterior,
    ) -> Result<Option<qvi::SparseTerminal>> {
        if self.forced_review.is_some() && time.to_bits() == self.root.0 {
            return Err(format!("{}: forced first-arrival row exceeds graph budget", qvi::COMPUTE_DEADLINE));
        }
        if self.paired {
            if !self.at_root(time, state)? && time < self.contract.dispose_until {
                if time < self.business_end() {
                    if let Some(leaf) = continuation_bound::paired_flat_leaf(&self.exit(), state)? {
                        return Ok(Some(self.value_leaf(state, leaf)?));
                    }
                    return self.continuation_cut(state);
                }
                // The subgraph already includes accrued wealth at its leaves.
                if let Some(leaf) = self.continuation_cut(state)? {
                    return Ok(Some(leaf));
                }
            }
            // An unresolved inventory suffix before T cannot use g early.
            return continuation_bound::disposal_leaf(&self.exit(), time, state)?
                .map(|leaf| self.value_leaf(state, leaf)).transpose();
        }
        if self.track_inventory {
            continuation_bound::disposal_leaf(&self.exit(), time, state)
        } else {
            continuation_bound::leaf(&self.exit(), time, state)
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
        if self.forced_review.is_some() && time.to_bits() == self.root.0 {
            return Ok(Some(true));
        }
        if time >= self.business_end() || (self.paired && self.at_root(time, state)?) {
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
    let mut budget = flat
        .as_ref()
        .filter(|b| b.covers_live_wait)
        .and_then(|b| b.filtered_bellman.clone());
    let mut candidates = Vec::new();
    for (flow, binding) in &scope.bindings {
        if !binding.plan.commands.is_empty() || binding.successor.is_some() {
            continue;
        }
        let mut add_wait = |key: String, seconds: f64| -> Result<()> {
            let nominal = proof.held_wait_value(flow, seconds)?;
            let value = match &budget {
                Some(budget) => budget
                    .measure
                    .transport_value(nominal, budget.incremental_value)?,
                None => nominal,
            };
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
    let root = match &budget {
        Some(budget) => budget
            .measure
            .transport_value(proof.root_value(), budget.incremental_value)?,
        None => proof.root_value(),
    };
    if let Some(budget) = &mut budget {
        budget.modeled_candidates = candidates
            .iter()
            .map(|(key, _, _, value)| (key.clone(), *value))
            .collect();
        budget.compare_to_baseline(key, &artifact.baseline_action)?;
    }
    let live = flat
        .as_ref()
        .filter(|v| v.covers_live_wait)
        .map(|v| v.value);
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
    error_report.full_horizon_path_risk =
        super::continuation_bound::flat_path_risk_bound(&policy, state, posterior, now_ns)?;
    error_report.filtered_bellman = budget;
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
    error_report.filtered_bellman = bound.filtered_bellman;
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

/// Candidate minus baseline, in the model's wealth units. A complete payoff
/// range transports filtering error. It cannot stand in for a missing Bellman
/// value at a cut where the inventory or disposal suffix was not valued.
fn paired_value_bound(
    nominal: Option<Interval>,
    budget: Option<qvi::ConditionedBellmanBudget>,
    pair: Option<&PairedWealthEvidence>,
    baseline_executable: bool,
) -> Result<(Option<Interval>, Option<Interval>)> {
    let (Some(nominal), Some(budget)) = (nominal, budget) else {
        return Ok((None, None));
    };
    let Some(pair) = pair else {
        return Ok(((budget.posterior_tv_upper == 0.0).then_some(nominal), None));
    };
    if nominal.upper < pair.payoff_range.lower || nominal.lower > pair.payoff_range.upper {
        return Ok((None, None));
    }
    let numerical = budget.transport_value(nominal, pair.payoff_range)?;
    let qualified = baseline_executable.then(|| numerical.add(pair.calibration_error)).transpose()?;
    Ok((Some(numerical), qualified))
}

/// Rank against an executable reference under the same continuation class,
/// joint kernel, absolute T and disposal g.
fn root_comparison(
    policy: &WindowPolicy<'_>,
    core: &EngineState,
    current: &JointPosterior,
    rooted: &JointPosterior,
    graph: &qvi::SparseSolution<JointPosterior>,
    now_ns: u64,
    request_time: Option<crate::request_budget::TimeRange>,
) -> Result<qvi::RootComparison> {
    use super::super::control::Action;
    let artifact = policy.artifact;
    let root = graph.nodes.get(graph.root).ok_or("missing paired Bellman root")?;
    let represented_risk = if policy.track_inventory {
        match represented_root_risk(policy, graph) {
            Ok(risk) => risk,
            Err(reason) => {
                policy.root_omissions.borrow_mut().push(format!("represented path risk: {reason}"));
                BTreeMap::new()
            }
        }
    } else {
        BTreeMap::new()
    };
    let kernel_version = policy.kernel().version()?;
    let endpoint = controller::fingerprint(current)?;
    let record = core.continuous_likelihood.as_ref().filter(|r| r.time == current.time);
    let policy_sha256 = controller::fingerprint(&(
        PAIRED_POLICY_VERSION, &kernel_version, policy.contract, artifact.expires_ns,
        policy.window, &artifact.baseline_action, artifact.contract_hash.as_deref(), &artifact.execution,
    ))?;
    let prefix_risk = record.and_then(|record| {
        match continuation_bound::verified_prefix_path_risk(
            &policy.kernel(), current, record, &kernel_version, &endpoint,
        ) {
            Ok(risk) => risk,
            Err(reason) => {
                policy.root_omissions.borrow_mut().push(format!("prefix path risk: {reason}"));
                None
            }
        }
    });
    let prefix_breach = prefix_risk.is_some_and(|risk| risk.lower > 0.0);
    let live_orders = core.orders.values().any(|order| !order.order.terminal);
    let pending_maker = core.commands.values().any(|intent| {
        matches!(intent.status, CommandStatus::Waiting | CommandStatus::Prepared
            | CommandStatus::Attempted | CommandStatus::Unknown)
            && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
    });
    let outstanding = core.ledger.position != 0
        || live_orders
        || pending_maker
        || !current.known_commands.is_empty();
    let protection_due = (core.protective_cancel_ttl_ns.is_some() && (live_orders || pending_maker))
        || (outstanding && (prefix_breach
            || core.safety.emergency_reason.is_some()
            || !core.halted.is_empty()
            || core.check_risk(now_ns).is_err()));
    let budget = if let Some(record) = record {
        match record.operator_error.control_value_budget(
            &kernel_version, &endpoint, current, record.support_projection.is_none(),
        ) {
            Ok(budget) => budget,
            Err(reason) => {
                policy.root_omissions.borrow_mut().push(format!("root posterior budget: {reason}"));
                None
            }
        }
    } else {
        None
    };
    let flat_path_risk = if current.known_mode == rooted.known_mode
        && current.known_coordinates == rooted.known_coordinates
    {
        match continuation_bound::flat_path_risk_bound(&policy.exit(), core, current, now_ns) {
            Ok(risk) => risk,
            Err(reason) => {
                policy.root_omissions.borrow_mut().push(format!("command-free path risk: {reason}"));
                None
            }
        }
    } else {
        None
    };
    let mut candidates = Vec::new();
    let mut checked_prefixes: BTreeMap<&str, Option<String>> = BTreeMap::new();
    for row in &root.actions {
        let (id, k) = split_review(&row.id)?;
        let plan = policy.scope.plan(rooted.known_mode, id)?.clone();
        let adds_risk = Artifact::adds_risk(&plan);
        let prefix_risk_refusal = checked_prefixes.entry(id).or_insert_with(|| {
            if plan.commands.is_empty() {
                return if protection_due {
                    Some("outstanding protection prevents discretionary Keep".into())
                } else {
                    core.check_risk(now_ns).err()
                };
            }
            if !request_time.is_some_and(|time| root_requests_admitted(&plan, &core.requests, time)) {
                return Some("current request ledger has no capacity for this prefix".into());
            }
            if adds_risk {
                if prefix_breach {
                    return Some("the causal physical prefix already has a verified breach".into());
                }
                if core.config.contract.fee_schedule.as_ref()
                    .is_none_or(|fees| !fees.eligible || fees.maker_fee_millibp != 0)
                {
                    return Some("eligible zero Maker fee is unavailable".into());
                }
                // The bound preview enforces the venue lattice and exact FSM.
                return core.preview_valuation_plan(&plan, now_ns, artifact.expires_ns)
                    .and_then(|prepared| prepared.check_risk(now_ns)).err();
            }
            core.preview_plan(&plan, now_ns, artifact.expires_ns).and_then(|prepared| {
                if plan.commands.iter().any(|command| prepared.safety_sendable(command.id, now_ns)) {
                    Ok(())
                } else {
                    Err("protective prefix has no executable first command".into())
                }
            }).err()
        }).clone();
        // First hits are absorbing. A verified breach in the causal prefix
        // bounds every continuation, even if none of its future risk is known.
        let same_policy_path_risk = plan.commands.is_empty().then_some(flat_path_risk).flatten()
            .or_else(|| prefix_risk.filter(|risk| risk.lower > 0.0).map(|risk| Interval {
                lower: risk.lower,
                upper: 1.0,
            }));
        let max = policy.kernel().maximum_review_seconds;
        candidates.push((row, adds_risk, qvi::RootActionComparison {
            action: row.id.clone(),
            plan,
            review_seconds: k.map_or(max, |index| max * 0.5_f64.powi(index as i32))
                .min(policy.end - rooted.time),
            model_delta: None,
            represented_delta: None,
            numerical_delta: None,
            qualified_delta: None,
            statistical_report: None,
            calibration_error: None,
            statistical_coordinates: None,
            paired_payoff_range: None,
            represented_path_risk: represented_risk.get(&row.id).copied(),
            same_policy_path_risk,
            prefix_risk_refusal,
            execution_assumption: Some("only newly selected Maker and eligible protective commands attempt at the modeled decision boundary; in-flight venue activation and receipts retain the released joint law".into()),
        }));
    }
    // Rank executable no-new-risk candidates first. Without one, a modeled
    // command-free review can provide diagnostics but cannot qualify a pair.
    let mut baseline = None;
    let mut baseline_key = None;
    for (index, (row, risk, candidate)) in candidates.iter().enumerate() {
        let Some(value) = row.restricted.as_ref() else { continue };
        if *risk { continue; }
        let protective = candidate.plan.commands.iter().any(|c| {
            matches!(c.action, Action::Cancel { .. } | Action::Reduce { .. })
        });
        let legal = candidate.prefix_risk_refusal.is_none();
        if !legal && protective {
            continue;
        }
        let lower = value.bounds()?.map(|bound| bound.lower);
        let key = (legal, protection_due && protective,
            lower.is_some(), lower.unwrap_or(value.value), row.id == artifact.baseline_action);
        let improves = baseline_key.as_ref().is_none_or(|&(legal, protects, bounded, score, default)| {
            key.0.cmp(&legal).then(key.1.cmp(&protects)).then(key.2.cmp(&bounded))
                .then(key.3.total_cmp(&score)).then(key.4.cmp(&default)).is_gt()
        });
        if improves {
            baseline = Some(index);
            baseline_key = Some(key);
        }
    }
    let baseline = baseline.ok_or_else(|| {
        let omissions = policy.root_omissions.borrow();
        if omissions.iter().any(|reason| qvi::compute_deadline(reason)) {
            format!("{}: no valued no-new-risk baseline; protective handling required", qvi::COMPUTE_DEADLINE)
        } else {
            "no modeled no-new-risk baseline; protective handling required".into()
        }
    })?;
    let baseline_executable = candidates[baseline].2.prefix_risk_refusal.is_none();
    let baseline_id = candidates[baseline].0.id.clone();
    let baseline_value = candidates[baseline].0.restricted.as_ref().ok_or("baseline value missing")?;
    let baseline_interval = baseline_value.bounds()?;
    let mut economic_best = 0.0;
    let mut economic_candidate = baseline_id.clone();
    for (index, (row, _, candidate)) in candidates.iter_mut().enumerate() {
        let Some(value) = row.restricted.as_ref() else { continue };
        if index == baseline {
            candidate.model_delta = Some(0.0);
            candidate.represented_delta = Some(Interval::point(0.0));
            candidate.numerical_delta = Some(Interval::point(0.0));
            continue;
        }
        let delta = value.value - baseline_value.value;
        candidate.model_delta = delta.is_finite().then_some(delta);
        let pair = artifact.action_evidence_summaries.iter().find_map(|summary| {
            if summary.mode != rooted.known_mode || summary.valid_from_ns > now_ns
                || summary.valid_until_ns < artifact.expires_ns
            {
                return None;
            }
            summary.comparisons.iter().find(|pair| {
                pair.policy_sha256 == policy_sha256 && pair.candidate == row.id
                    && pair.baseline == baseline_id
                    && pair.coordinates.len() == rooted.known_coordinates.len()
                    && pair.coordinates.iter().zip(&rooted.known_coordinates)
                        .all(|(interval, x)| interval.lower <= *x && *x <= interval.upper)
            }).map(|pair| (summary, pair))
        });
        if let Some((summary, pair)) = pair {
            candidate.statistical_report = Some(summary.report_sha256.clone());
            candidate.calibration_error = Some(pair.calibration_error);
            candidate.statistical_coordinates = Some(pair.coordinates.clone());
            candidate.paired_payoff_range = Some(pair.payoff_range);
            if pair.path_risk.is_some() {
                policy.root_omissions.borrow_mut().push(format!(
                    "{}: released path-risk report has no verified live suffix through T/g",
                    candidate.action,
                ));
            }
        }
        candidate.represented_delta = value.bounds()?.zip(baseline_interval)
            .map(|(value, reference)| value.sub(reference)).transpose()?;
        (candidate.numerical_delta, candidate.qualified_delta) = paired_value_bound(
            candidate.represented_delta, budget, pair.map(|(_, pair)| pair), baseline_executable,
        )?;
        if let Some(qualified) = candidate.qualified_delta {
            if qualified.lower > economic_best {
                economic_candidate = row.id.clone();
                economic_best = qualified.lower;
            }
        }
    }
    Ok(qvi::RootComparison {
        baseline: baseline_id,
        economic_candidate,
        posterior_budget: budget,
        protection_due,
        policy_sha256,
        candidates: candidates.into_iter().map(|(_, _, candidate)| candidate).collect(),
    })
}

type RootDecision = (qvi::Decision, Plan, String);

enum PairedDecision {
    Selected(Box<RootDecision>),
    Diagnostics(qvi::RootComparison),
}

fn paired_decision(
    policy: &WindowPolicy<'_>,
    core: &EngineState,
    information: &qvi::State,
    current: &JointPosterior,
    rooted: &JointPosterior,
    now_ns: u64,
    request_time: Option<crate::request_budget::TimeRange>,
    observation_only: bool,
) -> Result<PairedDecision> {
    let options = qvi::SparseOptions {
        end: policy.contract.dispose_until,
        ..policy.window.options.clone()
    };
    let graph = qvi::solve_sparse(policy, rooted.time, rooted, &options)?;
    let root = graph.nodes.get(graph.root).ok_or("missing paired Bellman root")?;
    if root.choice.is_none() {
        return Err(qvi::COMPUTE_DEADLINE.into());
    }
    let comparison = root_comparison(policy, core, current, rooted, &graph, now_ns, request_time)?;
    let artifact = policy.artifact;
    let executable_baseline = comparison.candidates.iter().any(|candidate| {
        candidate.action == comparison.baseline && candidate.prefix_risk_refusal.is_none()
    });
    let score = |candidate: &qvi::RootActionComparison| {
        if candidate.action == comparison.baseline {
            return executable_baseline.then_some(0.0);
        }
        if !observation_only {
            return comparison.eligible_improvement(candidate);
        }
        if !executable_baseline || comparison.protection_due || candidate.prefix_risk_refusal.is_some() {
            return None;
        }
        // A hard no-send assessment can select a bounded model forecast.
        // Prefer the calibrated interval when available and retain readiness
        // on the returned proposal independently of the forecast choice.
        candidate.qualified_delta.or(candidate.numerical_delta)
            .filter(|difference| difference.lower > 0.0)
            .map(|difference| difference.lower)
    };
    let mut candidates = comparison.candidates.iter().filter_map(|candidate| {
        score(candidate).map(|value| (candidate, value))
    }).collect::<Vec<_>>();
    let selectable = candidates.iter().map(|(candidate, _)| candidate.action.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    if observation_only && !executable_baseline
        && let Some(baseline) = comparison.candidates.iter().find(|row| row.action == comparison.baseline)
    {
        candidates.push((baseline, 0.0));
    }
    candidates.sort_by(|(a, av), (b, bv)| {
        bv.total_cmp(av).then_with(|| a.action.cmp(&b.action))
    });
    for (candidate, advantage) in candidates {
        let (action, _) = split_review(&candidate.action)?;
        let choice = if policy.scope.binding(rooted.known_mode, action)?.successor.is_none() {
            qvi::Choice::Wait(action.to_owned())
        } else {
            qvi::Choice::Intervene(action.to_owned())
        };
        let next_review = (rooted.time + candidate.review_seconds).min(policy.end);
        if next_review <= rooted.time {
            continue;
        }
        let comparable = selectable.contains(candidate.action.as_str());
        let mut omissions = policy.root_omissions.borrow().clone();
        omissions.push(policy.scope.paired_scope_summary());
        omissions.extend(policy.scope.omissions.iter().cloned());
        omissions.push("represented rows use the released activation and receipt law with conditional attempts; paired calibration must cover the numerical mesh and actual dispatch and feedback through fixed T/g".into());
        omissions.push("unsearched legal prices, lots and review times have no verified value upper bound".into());
        if observation_only {
            omissions.push("Shadow ranks executable prefixes by the positive lower bound of the calibrated or conditional modeled difference. The observation proposal carries no dispatch authority".into());
        }
        if comparison.protection_due && !comparable {
            omissions.push("no executable modeled protective prefix; Keep is a review-only fallback while independent Core protection and reconciliation remain due".into());
        }
        if let Some(catalog) = artifact.execution.as_ref().and_then(|e| e.catalog.as_ref()) {
            omissions.push(format!(
                "reference Maker lot range {:?}; model catalog lots {:?}",
                catalog.reference_maker_lot_range, catalog.order_lots,
            ));
        }
        let mut report = qvi::DecisionErrorReport::from_bounds(
            qvi::DecisionContinuation::JointRootedWindow,
            root.actions.iter().map(|row| qvi::DecisionCandidateBound {
                key: row.id.clone(),
                estimate: row.restricted.as_ref().map(|r| r.value),
                upper: None,
                selectable: selectable.contains(row.id.as_str()),
            }).collect(),
            comparable.then(|| candidate.action.clone()),
            None,
            omissions,
        )?;
        report.full_horizon_path_risk = candidate.same_policy_path_risk;
        report.root_comparison = Some(comparison.clone());
        let plan = candidate.plan.clone();
        let value = |id: &str| root.actions.iter().find(|row| row.id == id)
            .and_then(|row| row.restricted.as_ref()).map(|r| r.value);
        let decision = qvi::Decision {
            time: rooted.time,
            state: information.clone(),
            choice,
            value: value(&candidate.action).ok_or("paired action lacks continuation")?,
            continuation_value: value(&comparison.baseline).ok_or("paired baseline lacks continuation")?,
            advantage: (advantage > 0.0).then_some(advantage),
            next_review,
            error_report: report,
            epsilon_a: None,
            residual: None,
            unidentified: observation_only || !Artifact::adds_risk(&plan),
        };
        let hash = controller::fingerprint(&(
            ONLINE_POLICY_VERSION, graph.model_version.as_str(), core.sequence,
            &policy.root, &decision, &plan,
        ))?;
        if observation_only {
            return Ok(PairedDecision::Selected(Box::new((decision, plan, hash))));
        }
        match artifact.readiness(core, information, &decision, &plan, &hash,
            &artifact.identity()?.0, now_ns, false) {
            Ok(readiness) if readiness.admits_send() => {
                return Ok(PairedDecision::Selected(Box::new((decision, plan, hash))));
            }
            Ok(readiness) => policy.root_omissions.borrow_mut().push(format!(
                "{}: {}", candidate.action, readiness.refusal(),
            )),
            Err(reason) => policy.root_omissions.borrow_mut().push(format!("{}: {reason}", candidate.action)),
        }
    }
    Ok(PairedDecision::Diagnostics(comparison))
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
    observation_only: bool,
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
    let exit = JointExitPolicy { kernel: artifact.joint_kernel(runtime), artifact, contract };
    let inventory_cycle = !exit.resolved(posterior)?;
    let options = qvi::SparseOptions {
        end: if inventory_cycle || end >= business_end {
            contract.dispose_until
        } else {
            end
        },
        ..window.options.clone()
    };
    let now = server_accounting_time_range(state, now_ns);
    let (rooted, headroom) = artifact.rooted_execution_posterior(state, posterior, now)?;
    let mut paired_diagnostics = None;
    let mut paired_omissions = Vec::new();
    // Command valuations do not depend on the availability of a statistical
    // certificate. Both entry points bind and value the same legal prefix.
    let mode = artifact.model.modes.get(information.mode).ok_or(qvi::OUTSIDE_SUPPORT)?;
    if observation_only || !mode.interventions.is_empty() {
        let mut incremental = rooted.clone();
        incremental.branches.reset_accrued_wealth();
        let scope = artifact.build_action_scope(state, information, &incremental, now_ns, true)?;
        let paired = WindowPolicy {
            artifact,
            runtime,
            contract,
            window,
            end,
            scope: &scope,
            root: artifact.joint_kernel(runtime).state_key(time, &incremental)?,
            forced_review: None,
            track_inventory: runtime.law.path_risk.is_some(),
            paired: true,
            continuation_budget: Default::default(),
            root_omissions: Default::default(),
        };
        match paired_decision(&paired, state, information, posterior, &incremental, now_ns, now, observation_only) {
            Ok(PairedDecision::Selected(decision)) => return Ok(*decision),
            Ok(PairedDecision::Diagnostics(comparison)) => paired_diagnostics = Some(comparison),
            Err(reason) if observation_only => {
                if qvi::compute_deadline(&reason) {
                    if let Some((mut decision, plan, hash)) = structural_wait_decision(
                        &paired, state, information, posterior, &rooted, now_ns, &reason,
                    )? {
                        decision.error_report.omissions.extend(paired.root_omissions.into_inner());
                        decision.error_report.omissions.extend(scope.omissions.iter().cloned());
                        let hash = controller::fingerprint(&(hash, &decision.error_report))?;
                        return Ok((decision, plan, hash));
                    }
                }
                let omissions = paired.root_omissions.into_inner();
                return if omissions.is_empty() {
                    Err(reason)
                } else {
                    Err(format!("{reason}; {}", omissions.join(" | ")).into())
                };
            }
            Err(reason) => paired_omissions.push(format!("paired command evaluation: {reason}")),
        }
        if observation_only {
            return Err("paired Shadow comparison has no usable review".into());
        }
        paired_omissions.extend(paired.root_omissions.into_inner());
        paired_omissions.extend(scope.omissions.iter().cloned());
    }
    let scope = artifact.build_action_scope(state, information, &rooted, now_ns, false)?;
    if scope.bindings.is_empty() {
        return Err(format!("{}: no Core-bound joint root action; {}", qvi::OUTSIDE_SUPPORT, scope.evidence()).into());
    }
    let attach_paired_report = |(mut decision, plan, hash): (qvi::Decision, Plan, String)| {
        if paired_diagnostics.is_none() && paired_omissions.is_empty() {
            return Ok((decision, plan, hash));
        }
        decision.error_report.root_comparison = paired_diagnostics.clone();
        decision.error_report.omissions.extend(paired_omissions.iter().cloned());
        let hash = controller::fingerprint(&(hash, &decision.error_report))?;
        Ok((decision, plan, hash))
    };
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
                ).and_then(attach_paired_report);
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
        forced_review: None,
        track_inventory: inventory_cycle,
        paired: false,
        continuation_budget: Default::default(),
        root_omissions: Default::default(),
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
                return attach_paired_report(decision);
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
    let flat = continuation_bound::flat_policy_bounds(&policy.exit(), state, &rooted, now_ns)?;
    let mut filtered = flat
        .as_ref()
        .filter(|bound| {
            bound.covers_live_wait
                && information.mode == rooted.known_mode
                && information.coordinates == rooted.known_coordinates
                && rooted.known_coordinates == posterior.known_coordinates
        })
        .and_then(|bound| bound.filtered_bellman.clone());

    let mut eligible = Vec::new();
    for action in &root.actions {
        let (base, _) = split_review(&action.id)?;
        let plan = scope.plan(posterior.known_mode, base)?;
        if Artifact::adds_risk(plan) {
            continue;
        }
        let Some(restricted) = &action.restricted else { continue };
        let score = if let Some(budget) = &mut filtered
            && plan.commands.is_empty()
            && scope.binding(posterior.known_mode, base)?.successor.is_none()
        {
            let value = match restricted.bounds()? {
                Some(nominal) => budget.measure.transport_value(nominal, budget.incremental_value)?,
                None => budget.incremental_value,
            };
            budget.modeled_candidates.insert(action.id.clone(), value);
            value.lower
        } else {
            restricted.value
        };
        eligible.push((action, score));
    }
    let selectable: std::collections::BTreeSet<_> = eligible.iter()
        .map(|(action, _)| action.id.as_str()).collect();
    let (chosen, _) = eligible
    .into_iter()
    .max_by(|(a, av), (b, bv)| {
        av.total_cmp(bv)
            .then_with(|| {
                (a.id == artifact.baseline_action).cmp(&(b.id == artifact.baseline_action))
            })
            .then_with(|| b.id.cmp(&a.id))
    })
    .ok_or("no no-new-risk action in the rooted window; protective handling required")?;
    let chosen_value = chosen
        .restricted
        .as_ref()
        .ok_or("selected action lacks restricted value")?
        .value;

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
    } else if chosen_review.is_none() && mode.interventions.iter().any(|a| a.id == chosen_base)
    {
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
    let continuation_value = flow_values.into_iter().max_by(f64::total_cmp).unwrap_or(chosen_value);
    let advantage = if let Some(budget) = &mut filtered {
        budget.compare_to_baseline(&chosen.id, &artifact.baseline_action)?;
        None
    } else {
        (chosen.id != artifact.baseline_action).then_some(chosen_value - continuation_value)
    };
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
            let review = released_review(&kernel, &rooted, remaining, window.minimum_review_seconds, chosen_review)?;
            (flow.as_str(), review)
        }
        qvi::Choice::Intervene(_) => {
            let review = kernel.review_duration(&rooted, remaining)?;
            (artifact.baseline_action.as_str(), review)
        }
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
            .map(|action| {
                let in_scope = selectable.contains(action.id.as_str());
                let covered_wait = in_scope && is_flow(&action.id)?;
                Ok(qvi::DecisionCandidateBound {
                    key: action.id.clone(),
                    estimate: Some(action.restricted.as_ref().map_or(action.value, |safe| safe.value)),
                    upper: live_flow_value.filter(|_| covered_wait).map(|v| v.upper),
                    selectable: in_scope,
                })
            })
            .collect::<Result<Vec<_>>>()?,
        Some(chosen.id.clone()),
        live_flow_value.map(|v| v.lower),
        vec![
            "decision-to-durable-attempt law unavailable for send qualification".into(),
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
        if live_flow_value.is_some() {
            error_report.filtered_bellman = filtered;
        }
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
    if policy.track_inventory {
        let diagnostics = inventory_outcome(&policy, &full, &chosen.id)?;
        error_report.omissions.push(format!(
            "selected restricted policy through fixed T/g on represented kernel rows: final wealth {:?}, physical breach {:?}. Row approximation, omitted mass and live feedback differences require independent bounds",
            diagnostics.0, diagnostics.1
        ));
        // A latched physical hit survives every future action, including live
        // reoptimization. No graph-local success probability qualifies a wait.
        if state.check_exact_joint_support().is_ok()
            && state.continuous_likelihood.as_ref().is_some_and(|r| r.time == time)
            && state.continuous_joint.as_ref().is_some_and(|live| std::ptr::eq(live, posterior))
        {
            error_report.full_horizon_path_risk = continuation_bound::inventory_path_risk(
                &runtime.law, posterior, false,
            )?.filter(|p| p.lower > 0.0);
        }
    }
    let hash = controller::fingerprint(&(hash, &error_report))?;
    attach_paired_report((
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

/// Push observable mass down the *selected* restricted policy. Nodes can be
/// shared by several parents, including same-clock impulses, so process by
/// increasing time and decreasing intervention rank. The budgeted graph is
/// visited once and previously accrued wealth enters only at its leaves.
fn inventory_outcome(
    policy: &WindowPolicy<'_>,
    graph: &qvi::SparseSolution<JointPosterior>,
    root_choice: &str,
) -> Result<(Interval, Option<Interval>)> {
    fold_inventory_policy(policy, graph, root_choice, &mut [], &mut false)
}

fn fold_inventory_policy(
    policy: &WindowPolicy<'_>,
    graph: &qvi::SparseSolution<JointPosterior>,
    root_choice: &str,
    boundary_risk: &mut [crate::joint::wealth::ForecastBoundaryRisk],
    unknown_risk_mass: &mut bool,
) -> Result<(Interval, Option<Interval>)> {
    fold_inventory_with_terminal(policy, graph, root_choice, boundary_risk, unknown_risk_mass, None)
}

fn fold_inventory_with_terminal(
    policy: &WindowPolicy<'_>, graph: &qvi::SparseSolution<JointPosterior>, root_choice: &str,
    boundary_risk: &mut [crate::joint::wealth::ForecastBoundaryRisk], unknown_risk_mass: &mut bool,
    mut terminal_wealth: Option<&mut Option<Interval>>,
) -> Result<(Interval, Option<Interval>)> {
    let mut order = graph
        .nodes
        .iter()
        .enumerate()
        .map(|(index, node)| {
            Ok((
                node.time.to_bits(),
                std::cmp::Reverse(policy.intervention_rank(&node.state)?),
                index,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    order.sort_unstable();
    let zero = Interval::point(0.0);
    let mut reach = vec![zero; graph.nodes.len()];
    reach[graph.root] = Interval::point(1.0);
    let mut wealth = zero;
    let terminal = policy.business_end();
    if let Some(total) = &mut terminal_wealth {
        let root = &graph.nodes[graph.root];
        **total = if root.time == terminal {
            Some(super::super::wealth::represented_wealth(root.state.branches.iter())?)
        } else if root.time < terminal { Some(zero) } else { None };
    }

    let mut breach = policy.runtime.law.path_risk.as_ref().map(|_| zero);
    for (_, _, index) in order {
        let p = reach[index];
        if p.upper == 0.0 {
            continue;
        }
        let node = &graph.nodes[index];
        if node.actions.is_empty() {
            if node.time < terminal && let Some(total) = &mut terminal_wealth {
                **total = None;
            }

            let resolved = policy.stopped(node.time, &node.state)?;
            let suffix = if resolved {
                zero
            } else {
                node.restricted
                    .as_ref()
                    .ok_or("missing restricted leaf")?
                    .bounds()?
                    .ok_or("missing inventory continuation at numerical cut")?
            };
            wealth = wealth.add(
                p.mul(
                    super::super::wealth::represented_wealth(node.state.branches.iter())?
                        .add(suffix)?,
                )?,
            )?;
            if let Some(event) = breach {
                breach = match continuation_bound::inventory_path_risk(
                    &policy.runtime.law,
                    &node.state,
                    resolved,
                )? {
                    Some(probability) => Some(event.add(p.mul(probability)?)?),
                    None => None,
                };
            }
            for item in boundary_risk.iter_mut() {
                if let Some(acc) = item.probability {
                    let (probability, uncertain) = continuation_bound::represented_boundary_risk(
                        &policy.runtime.law, node.time, node.state.branches.iter(),
                        resolved, Some(item.boundary),
                    )?;
                    *unknown_risk_mass |= uncertain;
                    item.probability = match probability {
                        Some(v) => Some(acc.add(p.mul(v)?)?),
                        None => None,
                    };
                }
            }
            continue;
        }
        let action = if index == graph.root {
            node.actions
                .iter()
                .find(|a| a.id == root_choice && a.restricted.is_some())
        } else {
            // Same ordered max and same tie rule as SparseBuilder::finish.
            node.actions
                .iter()
                .filter_map(|a| Some((a, a.restricted.as_ref()?.value)))
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .map(|(a, _)| a)
        }
        .ok_or("missing selected inventory continuation")?;
        let weights = &action.edge_weights;
        if weights.len() != action.successors.len() {
            return Err("inconsistent selected observable row".into());
        }
        for (&weight, &child) in weights.iter().zip(&action.successors) {
            let mass = p.mul(weight)?;
            reach[child] = reach[child].add(mass)?;
            if node.time < terminal && let Some(total) = &mut terminal_wealth
                && let Some(accrued) = **total {
                let next = &graph.nodes[child];
                if next.time == terminal {
                    let at_t = super::super::wealth::represented_wealth(next.state.branches.iter())?;
                    **total = Some(accrued.add(mass.mul(at_t)?)?);
                } else if next.time > terminal {
                    **total = None;
                }
            }
        }
    }
    for item in boundary_risk {
        item.probability = item.probability.map(clamp_probability);
    }
    Ok((
        wealth,
        breach.map(clamp_probability),
    ))
}

/// Fold all root alternatives once. Each observable successor uses the same
/// restricted Bellman choice as the wealth comparison. A budget leaf before
/// resolution can still breach even when it has an enclosed cash value.
fn represented_root_risk(
    policy: &WindowPolicy<'_>,
    graph: &qvi::SparseSolution<JointPosterior>,
) -> Result<BTreeMap<String, Interval>> {
    let mut order = graph.nodes.iter().enumerate().map(|(index, node)| {
        Ok((node.time.to_bits(), std::cmp::Reverse(policy.intervention_rank(&node.state)?), index))
    }).collect::<Result<Vec<_>>>()?;
    order.sort_unstable();
    let unknown = Interval { lower: 0.0, upper: 1.0 };
    let mut event = vec![None; graph.nodes.len()];
    let mut result = BTreeMap::new();
    let continuation_budget = policy.continuation_budget.borrow();
    for (_, _, index) in order.into_iter().rev() {
        let node = &graph.nodes[index];
        if node.actions.is_empty() {
            if let ContinuationBudget::Valued { key, represented_risk: Some(risk), .. } = &*continuation_budget
                && node.time.to_bits() == key.0
                && policy.state_key(node.time, &node.state)? == *key
            {
                event[index] = Some(*risk);
                continue;
            }
            let resolved = policy.stopped(node.time, &node.state)?;
            event[index] = Some(continuation_bound::inventory_path_risk(
                &policy.runtime.law, &node.state, resolved,
            )?.unwrap_or(unknown));
            continue;
        }
        let evaluate = |action: &qvi::SparseActionValue| -> Result<Interval> {
            let row = &action.edge_weights;
            if row.len() != action.successors.len() {
                return Err("inconsistent represented risk row".into());
            }
            let bound = row.iter().zip(&action.successors).try_fold(
                Interval::point(0.0), |total, (&weight, &child)| {
                    let child = event.get(child).copied().flatten()
                        .ok_or("represented risk successor not folded")?;
                    total.add(weight.mul(child)?)
                },
            )?;
            Ok(clamp_probability(bound))
        };
        if index == graph.root {
            for action in node.actions.iter().filter(|action| action.restricted.is_some()) {
                result.insert(action.id.clone(), evaluate(action)?);
            }
        } else {
            let selected = node.actions.iter().filter_map(|action| {
                Some((action, action.restricted.as_ref()?.value))
            }).max_by(|a, b| a.1.total_cmp(&b.1));
            event[index] = Some(match selected {
                Some((action, _)) => evaluate(action)?,
                None => unknown,
            });
        }
    }
    Ok(result)
}

fn clamp_probability(p: Interval) -> Interval {
    Interval { lower: p.lower.max(0.0), upper: p.upper.min(1.0) }
}

#[cfg(test)]
mod inventory_tests;

impl Artifact {
    /// Stage of an open-loop forecast, including the pre-decision accrued
    /// component. Bundle cells share one mass across all order generations.
    pub fn forecast_bundle_stage(
        &self,
        forecast: &super::action_outcome::ActionOrderForecast,
    ) -> Result<crate::joint::wealth::ForecastStage> {
        let bundle = &forecast.outcome;
        self.check_forecast_identity(&forecast.value_hash, &bundle.kernel_version)?;
        let end_ns = forecast
            .clock_ns
            .checked_add(forecast.horizon_ns)
            .ok_or("forecast clock overflow")?;
        let end = *bundle
            .step_end_times
            .last()
            .ok_or("missing forecast endpoint")?;
        let duration = crate::joint::belief_qvi::model_time(0, forecast.horizon_ns)?;
        if forecast.horizon_ns == 0
            || end_ns > self.expires_ns
            || self.model_time(forecast.clock_ns)? != bundle.start
            || !end.is_finite()
            || (end - (bundle.start + duration)).abs()
                > (bundle.start + duration).abs().max(1.0) * 1e-12
        {
            return Err("forecast horizon differs from release clock".into());
        }
        let branches = || bundle.cells.iter().map(|c| &c.branch);
        Ok(crate::joint::wealth::ForecastStage {
            accrued_wealth: crate::joint::wealth::represented_wealth(branches())?,
            prefix_path_risk: continuation_bound::represented_risk(
                &self.joint.law,
                end,
                branches(),
                true,
            )?,
        })
    }

    fn check_forecast_identity(&self, value_hash: &str, kernel_version: &str) -> Result<()> {
        if self.value_hash()? != value_hash
            || self.current_joint_kernel_version()? != kernel_version
            || self.model_time(self.expires_ns)? != self.joint.options.end
        {
            return Err("forecast differs from fixed K/T/g value contract".into());
        }
        Ok(())
    }

    /// Evaluate one observation-conditioned endpoint shared by all hidden
    /// branches. Model-local no-new-risk feedback through absolute T, then g.
    /// Unknown suffixes/capacity return an error. A numeric mesh estimate
    /// survives a missing local error only with incremental_bound = None.
    pub fn forecast_endpoint_value(
        &self,
        value_hash: &str,
        kernel_version: &str,
        state: &JointPosterior,
    ) -> Result<crate::joint::wealth::ForecastEndpointValue> {
        self.forecast_policy_value(value_hash, kernel_version, state, None)
    }

    /// Q conditional on the Core-bound successor already incorporating this action's
    /// reset and assumed local attempts. The root flow is held until its first
    /// observable event, requested review, or T. Physical fills alone cannot stop it.
    /// `incremental_estimate` starts *after* the reset. Compare final wealth (or
    /// subtract the common pre-action accrued wealth) across distinct successors.
    pub fn forecast_action_value(
        &self,
        value_hash: &str,
        kernel_version: &str,
        action_successor: &JointPosterior,
        flow: &str,
        horizon_ns: u64,
    ) -> Result<crate::joint::wealth::ForecastEndpointValue> {
        let duration = crate::joint::belief_qvi::model_time(0, horizon_ns)?
            .min(self.joint.options.end - action_successor.time);
        self.forecast_review_value(value_hash, kernel_version, action_successor, flow, duration)
    }

    pub(super) fn forecast_review_value(
        &self,
        value_hash: &str,
        kernel_version: &str,
        action_successor: &JointPosterior,
        flow: &str,
        duration: f64,
    ) -> Result<crate::joint::wealth::ForecastEndpointValue> {
        if !duration.is_finite() || duration <= 0.0 || duration > self.maximum_review_seconds {
            return Err("forced review must be positive and within the released maximum (clipped at T)".into());
        }
        if !self.model.modes.get(action_successor.known_mode)
            .is_some_and(|mode| mode.flows.iter().any(|f| f.id == flow)) {
            return Err(format!("forced forecast flow unavailable: {flow}"));
        }
        self.forecast_policy_value(value_hash, kernel_version, action_successor, Some((flow, duration)))
    }

    fn forecast_policy_value(
        &self, value_hash: &str, kernel_version: &str, state: &JointPosterior,
        forced_review: Option<(&str, f64)>,
    ) -> Result<crate::joint::wealth::ForecastEndpointValue> {
        use crate::joint::wealth::{ForecastEndpointValue, ForecastStage, represented_wealth};
        self.check_forecast_identity(value_hash, kernel_version)?;
        let runtime = &self.joint;
        let contract = self.validate_joint_exit_contract(runtime)?;
        if state.time < 0.0 || state.time > runtime.options.end {
            return Err("forecast endpoint outside business clock".into());
        }
        let kernel = self.joint_kernel(runtime);
        kernel.validate_state(state.time, state)?;
        let stage = ForecastStage {
            accrued_wealth: represented_wealth(state.branches.iter())?,
            prefix_path_risk: continuation_bound::inventory_path_risk(&runtime.law, state, true)?,
        };
        let scope = ActionScope {
            source_mode: state.known_mode,
            bindings: Default::default(),
            order: vec![],
            omissions: vec![],
        };
        let window = &runtime.rooted_window;
        let policy = WindowPolicy {
            artifact: self,
            runtime,
            contract,
            window,
            end: (state.time + window.seconds).min(runtime.options.end),
            scope: &scope,
            root: kernel.state_key(state.time, state)?,
            forced_review,
            track_inventory: true,
            paired: false,
            continuation_budget: Default::default(),
            root_omissions: Default::default(),
        };
        let options = qvi::SparseOptions {
            end: contract.dispose_until,
            ..window.options.clone()
        };
        let graph = qvi::solve_sparse(&policy, state.time, state, &options)?;
        let root = &graph.nodes[graph.root];
        let best = root
            .actions
            .iter()
            .filter_map(|a| Some((a.id.as_str(), a.restricted.as_ref()?.value)))
            .max_by(|a, b| a.1.total_cmp(&b.1));
        let value = root
            .restricted
            .as_ref()
            .ok_or("forecast lacks restricted continuation")?;
        use crate::risk::PathRiskBoundary::*;
        let mut modeled_boundary_risk = [Margin, MaximumLoss, ProtectedWealth, AbsoluteQuantity,
            HoldingTime, ExposureTime].map(|boundary| crate::joint::wealth::ForecastBoundaryRisk {
                boundary,
                probability: runtime.law.path_risk.as_ref().map(|_| Interval::point(0.0)),
            });
        let mut unknown_risk_mass = false;
        let mut modeled_wealth_at_terminal = None;
        let (modeled_final_wealth, modeled_path_risk) = fold_inventory_with_terminal(
            &policy,
            &graph,
            best.map_or("", |v| v.0),
            &mut modeled_boundary_risk,
            &mut unknown_risk_mass,
            Some(&mut modeled_wealth_at_terminal),
        )?;
        let mut unsupported_reasons = Vec::new();
        let incremental_bound = value.bounds()?;
        if incremental_bound.is_none() {
            unsupported_reasons.push("selected policy lacks a numerical value error bound".into());
        }
        if runtime.law.path_risk.is_none() {
            unsupported_reasons.push("release lacks a path risk contract".into());
        } else if unknown_risk_mass {
            unsupported_reasons.push("incomplete path history or unresolved continuation risk on selected leaves".into());
        }
        let modeled_final_estimate = super::super::belief_qvi::joint_wealth(state) + value.value;
        if !modeled_final_estimate.is_finite() {
            return Err("nonfinite forecast final wealth".into());
        }
        Ok(ForecastEndpointValue {
            stage,
            incremental_estimate: value.value,
            incremental_bound,
            modeled_final_estimate,
            modeled_boundary_risk: modeled_boundary_risk.into(),
            unsupported_reasons,
            modeled_final_wealth,
            modeled_wealth_at_terminal,
            modeled_disposal_increment: modeled_wealth_at_terminal.map(|at_t| modeled_final_wealth.sub(at_t)).transpose()?,
            modeled_path_risk,
        })
    }
}
