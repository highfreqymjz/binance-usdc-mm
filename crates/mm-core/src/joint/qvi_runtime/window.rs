//! One fixed-T/g Bellman window for online decisions and action forecasts.
//!
//! The root compares Core-bound plans up to the next observation or review.
//! All alternatives share the released no-new-risk continuation before T and
//! the fixed disposal law g afterwards. Reviews are D / 2^k down to the
//! released minimum; unsearched legal quotes and review times are not bounded.
use super::*;
use std::collections::BTreeMap;

const REVIEW_TAG: &str = "@review:";
pub(super) const PAIRED_POLICY_VERSION: &str = "joint-fixed-T-paired-frozen-forecast-v14";
pub(super) const ONLINE_POLICY_VERSION: &str = "joint-online-fixed-T-paired-window-v55";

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

/// A kernel action and its optional shorter review plan (halving index k >= 1).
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

/// Owned by one immutable release. Only certified suffixes strictly after the
/// command-bound root and at or beyond W can be independent of that root.
#[derive(Debug, Default)]
pub(super) struct SuffixCache {
    entries: std::collections::VecDeque<([u8; 32], bool, qvi::SparseTerminal, Option<Interval>)>,
}

#[derive(Default)]
struct ContinuationBudget {
    spent: bool,
    rows: BTreeMap<[u8; 32], (qvi::SparseTerminal, Option<Interval>)>,
    reviews: BTreeMap<[u8; 32], qvi::SparseAction<JointPosterior>>,
}

fn suffix_key(state: &JointPosterior) -> Result<[u8; 32]> {
    crate::joint::shared::Interner::key(state)
}

#[derive(Default)]
struct RootOmissions {
    diagnostics: Vec<String>,
    compute_deadline: bool,
}

impl RootOmissions {
    fn record_action(&mut self, id: &str, reason: &str) {
        self.compute_deadline |= qvi::compute_deadline(reason);
        self.diagnostics.push(format!("{id}: {reason}"));
    }

    fn missing_baseline(&self) -> String {
        if self.compute_deadline {
            format!("{}: no valued no-new-risk baseline; protective handling required", qvi::COMPUTE_DEADLINE)
        } else {
            "no modeled no-new-risk baseline; protective handling required".into()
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
    /// A single first-arrival row at the post-attempt decision clock.
    forced_review: Option<(&'a str, f64)>,
    track_inventory: bool,
    prefix_checks: Option<RootPrefixChecks>,
    continuation_budget: std::cell::RefCell<ContinuationBudget>,
    root_omissions: std::cell::RefCell<RootOmissions>,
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

    fn paired_row(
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
        let duration = kernel.selected_review_duration(time, remaining, &next, held, review)?;
        let key = crate::joint::shared::Interner::key(&(duration.to_bits(), held, &next))?;
        let cached = self.continuation_budget.borrow().reviews.get(&key).cloned();
        let mut row = if let Some(row) = cached {
            row
        } else {
            let row = kernel.wait_action(&next, held, duration)?;
            let mut budget = self.continuation_budget.borrow_mut();
            if budget.reviews.len() < self.window.options.maximum_actions {
                budget.reviews.insert(key, row.clone());
            }
            row
        };
        row.id = id.into();
        // The successor carries command, fill and mark wealth. Price it once
        // at the leaves, including its arithmetic enclosure. Zero here refers
        // only to the represented row's immediate Bellman reward. Mesh and
        // live feedback discrepancies still need separate calibration.
        Ok(Self::wealth_at_leaves(row))
    }

    fn wealth_at_leaves(mut row: qvi::SparseAction<JointPosterior>) -> qvi::SparseAction<JointPosterior> {
        for outcome in &mut row.outcomes {
            outcome.reward = 0.0;
        }
        row
    }

    fn review_remaining(&self, time: f64, remaining: f64) -> f64 {
        // Keep the originally offered review at W on the extended graph.
        let cut = if time < self.end { self.end } else { self.business_end() };
        remaining.min(cut - time)
    }

    fn paired_menu(&self, state: &JointPosterior, remaining: f64, root: bool) -> Result<Vec<String>> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::ActionMenu);
        let kernel = self.kernel();
        let mut menu = Vec::new();
        if root {
            for id in &self.scope.order {
                let binding = self.scope.binding(state.known_mode, id)?;
                menu.push((id.as_str(), binding.successor.is_none(), Artifact::adds_risk(&binding.plan)));
            }
        } else {
            for (id, flow) in kernel.action_candidates(state)? {
                if (flow || !self.artifact.adds_risk_offline(state.known_mode, id)?)
                    && kernel.supports_action(state, id)?
                {
                    menu.push((id, flow, false));
                }
            }
            menu.sort_unstable_by_key(|&(id, flow, _)| (!flow, id != self.artifact.baseline_action, id));
        }
        let safe_count = menu.iter().take_while(|row| !row.2).count();
        let reviews = review_plans(kernel.maximum_review_seconds, self.window.minimum_review_seconds)?;
        let review_indices = std::iter::once(0).chain(
            reviews.iter().enumerate().filter_map(|(i, &review)| (review < remaining).then_some(i + 1)),
        );
        let mut candidates = Vec::new();
        for k in review_indices {
            candidates.extend((0..menu.len()).map(|index| (index, k)));
        }
        if root {
            let checks = self.prefix_checks.as_ref();
            let usable = |id| checks.is_none_or(|checked| checked.search_first(id));
            let protection = menu.iter().take(safe_count).position(|&(id, flow, _)| !flow && usable(id));
            let keep = menu.iter().take(safe_count).position(|&(id, flow, _)| {
                flow && id == self.artifact.baseline_action
            });
            let protection_first = checks.is_none_or(|checked| checked.protection_due);
            let mut counts = [[0; 2]; 2];
            let ranks: Vec<_> = menu.iter().map(|&(id, _, maker)| {
                let blocked = usize::from(!usable(id));
                let count = &mut counts[blocked][usize::from(maker)];
                let rank = *count;
                *count += 1;
                (blocked, rank, maker)
            }).collect();
            // Keep and the first executable protection are the anchors.
            // Interleave eligible protection, Maker and reviews first. A
            // refused prefix remains a diagnostic row, not an incumbent.
            candidates.sort_unstable_by_key(|&(index, k)| {
                let (blocked, rank, maker) = ranks[index];
                let priority = match (k, Some(index) == protection, Some(index) == keep) {
                    (0, true, _) => usize::from(!protection_first),
                    (0, _, true) => usize::from(protection_first),
                    _ => 2 + blocked,
                };
                (priority, rank + k, k, maker, index)
            });
        }
        Ok(candidates.into_iter().map(|(index, k)| {
            let id = menu[index].0;
            if k == 0 { id.to_owned() } else { format!("{id}{REVIEW_TAG}{k}") }
        }).collect())
    }

    fn paired_action(
        &self, time: f64, remaining: f64, state: &JointPosterior, root: bool, key: &str,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        let (id, review_index) = split_review(key)?;
        let flow = if root {
            self.scope.binding(state.known_mode, id)?.successor.is_none()
        } else {
            self.artifact.model.modes[state.known_mode].flows.iter().any(|flow| flow.id == id)
        };
        let maximum = self.kernel().maximum_review_seconds;
        let review = review_index.map_or(maximum, |index| maximum * 0.5_f64.powi(index as i32));
        let mut row = self.paired_row(time, remaining, state, id, flow, root, review)?;
        if row.outcomes.len() > self.window.options.maximum_outcomes {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        row.id = key.to_owned();
        Ok(row)
    }

    fn business_end(&self) -> f64 {
        self.runtime.options.end
    }

    fn value_leaf(&self, state: &JointPosterior, suffix: qvi::SparseTerminal) -> Result<qvi::SparseTerminal> {
        let Some(error) = suffix.error else {
            let value = super::super::belief_qvi::joint_wealth(state) + suffix.value;
            return if value.is_finite() {
                Ok(qvi::SparseTerminal { value, error: None })
            } else {
                Err("nonfinite represented liquidation wealth".into())
            };
        };
        let accrued = super::super::wealth::represented_wealth(state.branches.iter())?;
        let final_wealth = Interval::point(suffix.value)
            .add(Interval { lower: -error, upper: error })?
            .add(accrued)?;
        enclosed_leaf(final_wealth.lower, final_wealth.upper)
            .ok_or_else(|| "nonfinite represented liquidation wealth enclosure".into())
    }

    /// Give one cut a separate solve under the released continuation budget.
    /// Reuse it for the same future-control state, adding each cut's accrued
    /// wealth separately. Physical risk resources remain in the cache key.
    fn continuation_cut(&self, state: &JointPosterior) -> Result<Option<qvi::SparseTerminal>> {
        let mut normalized = state.clone();
        normalized.branches.reset_accrued_wealth();
        let key = suffix_key(&normalized)?;
        if let Some((value, _)) = self.continuation_budget.borrow().rows.get(&key) {
            qvi::profile::count(|c| {
                c.continuation_reuses += 1;
                c.continuation_local_hits += 1;
            });
            return self.value_leaf(state, value.clone()).map(Some);
        }
        let shared_key = (state.time > f64::from_bits(self.root.0) && state.time >= self.end
            && std::ptr::eq(self.runtime, &self.artifact.joint)
            && self.runtime.exit.as_ref().is_some_and(|g| std::ptr::eq(g, self.contract))
            && std::ptr::eq(self.window, &self.runtime.rooted_window)).then_some(key);
        if let Some(digest) = shared_key
            && matches!(self.artifact.validation_cache.get(), Some(Ok(())))
            && let Some(table) = &self.artifact.paired_continuation_v1
            && let Some(row) = table.get(&crate::journal::hex(&digest))
            && (!self.track_inventory || row.represented_risk.is_some())
            && let Some(value) = enclosed_leaf(row.incremental.lower, row.incremental.upper)
        {
            self.continuation_budget.borrow_mut().rows.insert(key, (value.clone(), row.represented_risk));
            qvi::profile::count(|c| {
                c.continuation_reuses += 1;
                c.continuation_release_hits += 1;
            });
            return self.value_leaf(state, value).map(Some);
        }
        if let Some(digest) = shared_key
            && let Ok(cache) = self.artifact.continuation_cache.try_lock()
            && let Some((_, _, value, risk)) = cache.entries.iter().find(|(id, track, ..)| {
                *id == digest && *track == self.track_inventory
            })
        {
            self.continuation_budget.borrow_mut().rows.insert(key, (value.clone(), *risk));
            qvi::profile::count(|c| {
                c.continuation_reuses += 1;
                c.continuation_cross_event_hits += 1;
            });
            return self.value_leaf(state, value.clone()).map(Some);
        }
        if std::mem::replace(&mut self.continuation_budget.borrow_mut().spent, true) {
            qvi::profile::count(|c| c.continuation_solve_budget_misses += 1);
            return Ok(None);
        }
        qvi::profile::count(|c| c.continuation_solves += 1);
        let graph = match qvi::solve_sparse(&PairedContinuation(self), state.time, &normalized, &self.contract.options) {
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
            match represented_root_risk(self, &graph, false) {
                Ok(risk) => root.choice.as_ref().and_then(|id| risk.get(id)).copied(),
                Err(reason) => {
                    self.root_omissions.borrow_mut().diagnostics.push(format!("represented continuation risk: {reason}"));
                    None
                }
            }
        } else {
            None
        };
        if let Some(digest) = shared_key
            && (!self.track_inventory || represented_risk.is_some())
            && let Ok(mut cache) = self.artifact.continuation_cache.try_lock()
        {
            if cache.entries.len() >= self.contract.options.maximum_states.min(256) {
                cache.entries.pop_front();
            }
            cache.entries.push_back((digest, self.track_inventory, value.clone(), represented_risk));
        }
        self.continuation_budget.borrow_mut().rows.insert(key, (value.clone(), represented_risk));
        self.value_leaf(state, value).map(Some)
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
        self.paired_row(time, remaining, &state, &rule.action_id, flow, false,
            self.kernel().maximum_review_seconds)
    }
}

/// The same no-new-risk feedback before T and fixed g after T, with no
/// recursive continuation solve. Outstanding claims stay in the posterior.
struct PairedContinuation<'a, 'b>(&'a WindowPolicy<'b>);

impl qvi::SparseInformationModel for PairedContinuation<'_, '_> {
    type State = JointPosterior;

    fn version(&self) -> Result<String> {
        controller::fingerprint(&(self.0.version()?, "paired-continuation-v2"))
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

    fn enclosed_suffix(&self, time: f64, state: &JointPosterior) -> Result<Option<qvi::SparseTerminal>> {
        self.0.enclosed_suffix(time, state)
    }

    fn actions(&self, time: f64, remaining: f64, state: &JointPosterior) -> Result<Vec<qvi::SparseAction<JointPosterior>>> {
        self.0.actions(time, remaining, state)
    }

    fn action_ids(&self, time: f64, remaining: f64, state: &JointPosterior) -> Result<Option<Vec<String>>> {
        self.0.action_ids(time, remaining, state)
    }

    fn expand_action(
        &self, time: f64, remaining: f64, state: &JointPosterior, id: &str,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        self.0.expand_action(time, remaining, state, id)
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
            "joint-rooted-window-v18",
            self.artifact.time_origin_ns,
            self.artifact.joint_kernel_version(self.runtime)?,
            self.contract,
            self.window.seconds.to_bits(),
            self.window.minimum_review_seconds.to_bits(),
            PAIRED_POLICY_VERSION,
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
    fn enclosed_suffix(&self, time: f64, state: &JointPosterior) -> Result<Option<qvi::SparseTerminal>> {
        // The root still needs an actual choice, including its first review.
        // At a later flat endpoint the proof covers every released no-new-risk
        // flow through the same T/g, so expanding those observations has no
        // economic value. `stopped` remains false; the risk fold treats the
        // suffix as unexpanded and keeps its possible breach mass.
        if time > f64::from_bits(self.root.0) && time < self.business_end() {
            continuation_bound::paired_flat_leaf(&self.exit(), state)?
                .map(|leaf| self.value_leaf(state, leaf)).transpose()
        } else {
            Ok(None)
        }
    }
    fn terminal(&self, time: f64, state: &JointPosterior) -> Result<qvi::SparseTerminal> {
        if time >= self.contract.dispose_until || self.stopped(time, state)? {
            return self.value_leaf(state, self.exit().terminal(time, state)?);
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
            let row = self.kernel().selected_review(
                time, remaining.min(self.business_end() - time), state, flow, duration,
            )?;
            return Ok(vec![Self::wealth_at_leaves(row)]);
        }
        if time >= self.business_end() {
            return Ok(vec![self.modeled_disposal_row(time, remaining, state)?]);
        }
        let remaining = self.review_remaining(time, remaining);
        let at_root = self.at_root(time, state)?;
        let menu = self.paired_menu(state, remaining, at_root)?;
        if menu.len() > self.window.options.maximum_actions {
            return Err(qvi::COMPUTE_DEADLINE.into());
        }
        menu.iter().map(|id| self.paired_action(time, remaining, state, at_root, id)).collect()
    }

    fn action_ids(&self, time: f64, remaining: f64, state: &JointPosterior) -> Result<Option<Vec<String>>> {
        if time >= self.business_end()
            || (self.forced_review.is_some() && time.to_bits() == self.root.0)
        {
            return Ok(None);
        }
        self.paired_menu(state, self.review_remaining(time, remaining), false).map(Some)
    }

    fn root_action_ids(&self, time: f64, remaining: f64, state: &JointPosterior) -> Result<Option<Vec<String>>> {
        if time < self.business_end() && self.at_root(time, state)? {
            self.paired_menu(state, self.review_remaining(time, remaining), true).map(Some)
        } else {
            Ok(None)
        }
    }

    fn expand_action(
        &self, time: f64, remaining: f64, state: &JointPosterior, id: &str,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        self.paired_action(time, self.review_remaining(time, remaining), state, false, id)
    }

    fn expand_root_action(
        &self, time: f64, remaining: f64, state: &JointPosterior, id: &str,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        self.paired_action(time, self.review_remaining(time, remaining), state, true, id)
    }

    fn refine_root_order(
        &self,
        valued: &[qvi::SparseActionValue],
        remaining: &mut [String],
    ) -> Result<()> {
        use super::super::control::Action;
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
        let Some((last, previous)) = valued.split_last() else { return Ok(()) };
        let usable = |id: &str| {
            self.prefix_checks.as_ref().is_none_or(|checks| {
                split_review(id).is_ok_and(|(base, _)| checks.search_first(base))
            })
        };
        if !usable(&last.id) { return Ok(()); }
        let selected_plan = plan(&last.id)?;
        let Some((side, order, price, lots)) = quote(selected_plan) else { return Ok(()) };
        let Some(lower) = last.restricted.as_ref().map(|row| row.bounds()).transpose()?.flatten()
            .map(|bound| bound.lower) else { return Ok(()) };
        let mut reference_upper: Option<f64> = None;
        let (selected_action, selected_review) = split_review(&last.id)?;
        let mut compared_review = false;
        for row in previous {
            if !usable(&row.id) { continue; }
            let bound = row.restricted.as_ref().map(|row| row.bounds()).transpose()?.flatten();
            if Artifact::adds_risk(plan(&row.id)?) {
                compared_review |= split_review(&row.id)?.0 == selected_action;
                if bound.is_some_and(|bound| bound.lower >= lower) {
                    return Ok(()); // Not a new bounded Maker incumbent.
                }
            } else if let Some(bound) = bound {
                reference_upper = Some(reference_upper.map_or(bound.upper, |upper| upper.max(bound.upper)));
            }
        }
        if reference_upper.is_none_or(|upper| lower <= upper) {
            return Ok(());
        }
        // A strict improvement promotes a neighbor in the same command DAG.
        // Other rows stay on the frontier. This orders the budget; it proves
        // no monotonicity or bound on the rows that remain unvisited.
        let same_prefix = |candidate: &Plan| {
            candidate.commands.len() == selected_plan.commands.len()
                && candidate.commands.iter().zip(&selected_plan.commands).all(|(other, chosen)| {
                    other.after_ack == chosen.after_ack && match (&other.action, &chosen.action) {
                        (Action::Post { side: a, .. }, Action::Post { side: b, .. }) => a == b,
                        (Action::Amend { key: a, .. }, Action::Amend { key: b, .. }) => a == b,
                        (a, b) => a == b,
                    }
                })
        };
        let mut first_maker = None;
        let mut nearest = None;
        let review = selected_review.unwrap_or(0);
        for (index, id) in remaining.iter().enumerate() {
            if !usable(id) { continue; }
            let candidate = plan(id)?;
            if !Artifact::adds_risk(candidate) {
                continue;
            }
            first_maker.get_or_insert(index);
            if !same_prefix(candidate) {
                continue;
            }
            let Some((other_side, other_order, other_price, other_lots)) = quote(candidate)
                else { continue };
            if (side, order) != (other_side, other_order)
                || (compared_review && (price, lots) == (other_price, other_lots))
            {
                continue;
            }
            let distance = (
                price.abs_diff(other_price), lots.abs_diff(other_lots),
                review.abs_diff(split_review(id)?.1.unwrap_or(0)), index,
            );
            if nearest.is_none_or(|best| distance < best) {
                nearest = Some(distance);
            }
        }
        if let (Some(first), Some((_, _, _, neighbor))) = (first_maker, nearest) {
            remaining.swap(first, neighbor);
        }
        Ok(())
    }

    fn retain_edge_weights(&self) -> bool {
        self.track_inventory
    }

    fn omit_root_action(&self, id: &str, reason: &str) -> bool {
        if self.scope.bindings.is_empty() {
            return false; // Offline forecasts must not drop their forced row.
        }
        self.root_omissions.borrow_mut().record_action(id, reason);
        true
    }

    fn budget_leaf(
        &self,
        time: f64,
        state: &JointPosterior,
    ) -> Result<Option<qvi::SparseTerminal>> {
        if self.forced_review.is_some() && time.to_bits() == self.root.0 {
            return Err(format!("{}: forced first-arrival row exceeds graph budget", qvi::COMPUTE_DEADLINE));
        }
        if self.at_root(time, state)? {
            return Ok(None);
        }
        if time < self.business_end()
            && let Some(leaf) = continuation_bound::paired_flat_leaf(&self.exit(), state)?
        {
            return self.value_leaf(state, leaf).map(Some);
        }
        if time < self.contract.dispose_until && let Some(leaf) = self.continuation_cut(state)? {
            return Ok(Some(leaf));
        }
        // An unresolved inventory suffix before T cannot use g early.
        continuation_bound::disposal_leaf(&self.exit(), time, state)?
            .map(|leaf| self.value_leaf(state, leaf)).transpose()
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
        if time >= self.business_end() || self.at_root(time, state)? {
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
            error_report,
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
    let qualified = pair.calibration_error
        .map(|error| numerical.add(error))
        .transpose()?;
    Ok((Some(numerical), qualified))
}

struct RootPrefixCheck {
    refusal: Option<String>,
    /// Public-market feasibility under the flat conditional Shadow scope.
    /// Never a substitute for the missing account prefix qualification.
    public_post: bool,
    command_free: bool,
}

struct RootPrefixChecks {
    entries: BTreeMap<String, RootPrefixCheck>,
    prefix_risk: Option<Interval>,
    protection_due: bool,
    conditional_public_reference: bool,
}

impl RootPrefixChecks {
    fn search_first(&self, id: &str) -> bool {
        self.entries.get(id).is_some_and(|row| {
            row.refusal.is_none() || row.public_post || (self.conditional_public_reference && row.command_free)
        })
    }
}

/// Check each concrete prefix once, before spending any joint outcome budget.
/// Review variants share the check; independent risk and value still follow.
fn check_root_prefixes(
    policy: &WindowPolicy<'_>,
    core: &EngineState,
    current: &JointPosterior,
    rooted: &JointPosterior,
    now_ns: u64,
    request_time: Option<crate::request_budget::TimeRange>,
    observation_only: bool,
) -> Result<RootPrefixChecks> {
    use super::super::control::Action;
    let artifact = policy.artifact;
    let kernel_version = policy.kernel().version()?;
    let endpoint = controller::fingerprint(current)?;
    let record = core.continuous_likelihood.as_ref().filter(|r| r.time == current.time);
    let prefix_risk = record.and_then(|record| {
        match continuation_bound::verified_prefix_path_risk(
            &policy.kernel(), current, record, &kernel_version, &endpoint,
        ) {
            Ok(risk) => risk,
            Err(reason) => {
                policy.root_omissions.borrow_mut().diagnostics.push(format!("prefix path risk: {reason}"));
                None
            }
        }
    });
    let keep_refusal = core.check_risk(now_ns).err();
    let prefix_breach = prefix_risk.is_some_and(|risk| risk.lower > 0.0);
    let live_orders = core.orders.values().any(|order| !order.order.terminal);
    let unresolved = |intent: &crate::engine::Intent| {
        matches!(intent.status, CommandStatus::Waiting | CommandStatus::Prepared
            | CommandStatus::Attempted | CommandStatus::Unknown)
    };
    let pending_maker = core.commands.values().any(|intent| {
        unresolved(intent) && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
    });
    let outstanding = core.ledger.position != 0
        || live_orders
        || core.commands.values().any(unresolved)
        || !core.terminal_reports.is_empty()
        || !policy.exit().resolved(current)?;
    let protection_due = (core.protective_cancel_ttl_ns.is_some() && (live_orders || pending_maker))
        || (outstanding && (prefix_breach
            || core.safety.emergency_reason.is_some()
            || !core.halted.is_empty()
            || keep_refusal.is_some()));
    // A public-only Core starts unreconciled and must stay that way. This
    // assumption is only for no-send comparison at a physically flat model
    // root. Never clear the reconciliation latch or ignore another halt.
    let public_shadow = observation_only && core.health.is_none() && !outstanding
        && !prefix_breach && !protection_due
        && core.halted.iter().all(|reason| reason == "reconciliation_required")
        && core.safety.emergency_reason.is_none() && core.authority_faults.is_empty()
        && core.config.mandate.expires_ns == Some(artifact.expires_ns)
        && policy.exit().resolved(rooted)?;
    let market_authority = if core.authority_faults.is_empty() {
        core.authority_rate_gate(now_ns)
    } else {
        Err("official source unavailable".into())
    };
    let conditional_public_reference = if public_shadow {
        // Valuation of a hypothetical Maker action: the horizon only. The
        // public Shadow mandate holds no quote, exposure or exit authority
        // and never sends; that stays with check_risk_horizon.
        let checked = core.check_evaluation_horizon(now_ns)
            .and_then(|()| market_authority.clone())
            .and_then(|()| core.official_mark.as_ref().map(|_| ())
                .ok_or_else(|| "public Shadow lacks an official mark for exit support".into()));
        match checked {
            Ok(()) => true,
            Err(reason) => {
                policy.root_omissions.borrow_mut().diagnostics.push(format!("public Shadow prefix: {reason}"));
                false
            }
        }
    } else {
        false
    };
    let mut entries = BTreeMap::new();
    for (id, binding) in &policy.scope.bindings {
        let plan = &binding.plan;
        let adds_risk = Artifact::adds_risk(plan);
        let mut public_post = false;
        let refusal = (|| {
            if plan.commands.is_empty() {
                return if protection_due {
                    Some("outstanding protection prevents discretionary Keep".into())
                } else {
                    keep_refusal.clone()
                };
            }
            if !request_time.is_some_and(|time| root_requests_admitted(plan, &core.requests, time)) {
                return Some("current request ledger has no capacity for this prefix".into());
            }
            if adds_risk {
                if prefix_breach {
                    return Some("the causal physical prefix already has a verified breach".into());
                }
                if protection_due {
                    return Some("outstanding protection prevents new Maker risk".into());
                }
                if let Err(reason) = &market_authority {
                    return Some(reason.clone());
                }
                let capabilities = &core.config.contract.capabilities;
                if !observation_only && plan.commands.iter().any(|command| match command.action {
                    Action::Post { .. } => !capabilities.post_only,
                    Action::Amend { .. } => !capabilities.amend_loses_priority,
                    _ => false,
                }) {
                    return Some("Maker execution capability is unavailable".into());
                }
                if core.config.contract.fee_schedule.as_ref()
                    .is_none_or(|fees| !fees.usable_at(now_ns / 1_000_000))
                {
                    return Some("eligible signed Maker fee schedule is unavailable at this cut".into());
                }
                for command in &plan.commands {
                    let side = match command.action {
                        Action::Post { side, .. } => Some(i64::from(side)),
                        Action::Amend { ref key, .. } => core.orders.get(&key.id).map(|o| o.order.side),
                        _ => continue,
                    };
                    let Some(side @ (-1 | 1)) = side else {
                        return Some("Maker command lacks a valid quote side".into());
                    };
                    if !observation_only && !core.config.mandate.allows_side(side) {
                        return Some("Maker side is outside the current mandate".into());
                    }
                    if let Err(reason) = core.passive_quote_eligibility(&command.action, now_ns) {
                        return Some(reason);
                    }
                }
                if conditional_public_reference {
                    match &binding.public_post_exposure {
                        Some(Ok(())) => public_post = true,
                        Some(Err(reason)) => return Some(reason.clone()),
                        None => {}
                    }
                }
            }
            binding.refusal.clone()
        })();
        entries.insert(id.clone(), RootPrefixCheck { refusal, public_post, command_free: plan.commands.is_empty() });
    }
    Ok(RootPrefixChecks { entries, prefix_risk, protection_due, conditional_public_reference })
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
) -> Result<qvi::RootComparison> {
    use super::super::control::Action;
    let artifact = policy.artifact;
    let root = graph.nodes.get(graph.root).ok_or("missing paired Bellman root")?;
    let represented_risk = if policy.track_inventory {
        match represented_root_risk(policy, graph, true) {
            Ok(risk) => risk,
            Err(reason) => {
                policy.root_omissions.borrow_mut().diagnostics.push(format!("represented path risk: {reason}"));
                BTreeMap::new()
            }
        }
    } else {
        BTreeMap::new()
    };
    let kernel_version = policy.kernel().version()?;
    let endpoint = controller::fingerprint(current)?;
    let record = core.continuous_likelihood.as_ref().filter(|r| r.time == current.time);
    let policy_sha256 = artifact.paired_policy_identity()?;
    let prefixes = policy.prefix_checks.as_ref().ok_or("paired decision lacks checked root prefixes")?;
    let RootPrefixChecks { prefix_risk, protection_due, .. } = prefixes;
    let (prefix_risk, protection_due) = (*prefix_risk, *protection_due);
    let budget = if let Some(record) = record {
        match record.operator_error.control_value_budget(
            &kernel_version, &endpoint, current, record.support_projection.is_none(),
        ) {
            Ok(budget) => budget,
            Err(reason) => {
                policy.root_omissions.borrow_mut().diagnostics.push(format!("root posterior budget: {reason}"));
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
                policy.root_omissions.borrow_mut().diagnostics.push(format!("command-free path risk: {reason}"));
                None
            }
        }
    } else {
        None
    };
    let mut candidates = Vec::new();
    for row in &root.actions {
        let (id, k) = split_review(&row.id)?;
        let plan = policy.scope.plan(rooted.known_mode, id)?.clone();
        let adds_risk = Artifact::adds_risk(&plan);
        let checked = prefixes.entries.get(id).ok_or("valued row lacks a checked Core prefix")?;
        let prefix_risk_refusal = checked.refusal.clone();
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
            paired_coordinates: None,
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
    let baseline = baseline.ok_or_else(|| policy.root_omissions.borrow().missing_baseline())?;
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
            candidate.calibration_error = pair.calibration_error;
            if pair.calibration_error.is_some() {
                candidate.statistical_report = Some(summary.report_sha256.clone());
            }
            candidate.paired_coordinates = Some(pair.coordinates.clone());
            candidate.paired_payoff_range = Some(pair.payoff_range);
            if pair.path_risk.is_some() {
                policy.root_omissions.borrow_mut().diagnostics.push(format!(
                    "{}: released path-risk report has no verified live suffix through T/g",
                    candidate.action,
                ));
            }
        }
        candidate.represented_delta = value.bounds()?.zip(baseline_interval)
            .map(|(value, reference)| value.sub(reference)).transpose()?;
        (candidate.numerical_delta, candidate.qualified_delta) = paired_value_bound(
            candidate.represented_delta, budget, pair.map(|(_, pair)| pair),
        )?;
        let unavailable = match (candidate.represented_delta, budget, candidate.numerical_delta) {
            (None, _, _) => Some("no enclosed continuation for both sides through T/g"),
            (_, None, _) => Some("conditioned root posterior error bound unavailable"),
            (_, Some(_), None) if candidate.paired_payoff_range.is_none() => {
                Some("posterior transport requires a complete paired payoff range covering omitted states")
            }
            (_, Some(_), None) => Some("represented wealth difference conflicts with the released payoff range"),
            _ => None,
        };
        if let Some(reason) = unavailable {
            policy.root_omissions.borrow_mut().diagnostics.push(format!("{} vs {baseline_id}: {reason}", candidate.action));
        }
        if let Some(qualified) = candidate.qualified_delta {
            if qualified.lower > economic_best {
                economic_candidate = row.id.clone();
                economic_best = qualified.lower;
            }
        }
    }
    let public_shadow_candidate = if !baseline_executable && candidates[baseline].2.plan.commands.is_empty()
    {
        candidates.iter().filter_map(|(row, _, candidate)| {
            let id = split_review(&row.id).ok()?.0;
            if !prefixes.entries.get(id).is_some_and(|checked| checked.public_post)
                || candidate.represented_path_risk.is_some_and(|risk| risk.lower > 0.0)
            {
                return None;
            }
            let lower = shadow_value_lower(candidate)?;
            Some((&row.id, lower))
        }).max_by(|(a, av), (b, bv)| av.total_cmp(bv).then_with(|| b.cmp(a)))
            .map(|(id, _)| id.clone())
    } else {
        None
    };
    Ok(qvi::RootComparison {
        baseline: baseline_id,
        economic_candidate,
        public_shadow_candidate,
        posterior_budget: budget,
        protection_due,
        policy_sha256,
        candidates: candidates.into_iter().map(|(_, _, candidate)| candidate).collect(),
    })
}

fn shadow_value_lower(candidate: &qvi::RootActionComparison) -> Option<f64> {
    let represented_only = if candidate.paired_payoff_range.is_none() {
        candidate.represented_delta
    } else {
        None
    };
    candidate.qualified_delta.or(candidate.numerical_delta).or(represented_only)
        .map(|difference| difference.lower).filter(|lower| *lower > 0.0)
}

type RootDecision = (qvi::Decision, Plan, String);

fn paired_decision(
    policy: &WindowPolicy<'_>,
    core: &EngineState,
    information: &qvi::State,
    current: &JointPosterior,
    rooted: &JointPosterior,
    now_ns: u64,
    observation_only: bool,
) -> Result<RootDecision> {
    let options = qvi::SparseOptions {
        end: policy.contract.dispose_until,
        ..policy.window.options.clone()
    };
    let graph = qvi::solve_sparse(policy, rooted.time, rooted, &options)?;
    let root = graph.nodes.get(graph.root).ok_or("missing paired Bellman root")?;
    if root.choice.is_none() {
        return Err(qvi::COMPUTE_DEADLINE.into());
    }
    let comparison = root_comparison(policy, core, current, rooted, &graph, now_ns)?;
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
        // Shadow can rank the represented posterior when the payoff range
        // needed to transport its value is unavailable. Real always uses
        // eligible_improvement, which requires both independent qualifications.
        shadow_value_lower(candidate)
    };
    let mut candidates = comparison.candidates.iter().filter_map(|candidate| {
        score(candidate).map(|value| (candidate, value))
    }).collect::<Vec<_>>();
    let selectable = candidates.iter().map(|(candidate, _)| candidate.action.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    candidates.sort_by(|(a, av), (b, bv)| {
        bv.total_cmp(av).then_with(|| a.action.cmp(&b.action))
    });
    if let Some(id) = &comparison.public_shadow_candidate
        && let Some(candidate) = comparison.candidates.iter().find(|row| &row.action == id)
    {
        candidates.push((candidate, 0.0));
    }
    if !executable_baseline
        && let Some(baseline) = comparison.candidates.iter().find(|row| row.action == comparison.baseline)
    {
        candidates.push((baseline, 0.0));
    }
    let mut refused = None;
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
        let mut omissions = policy.root_omissions.borrow().diagnostics.clone();
        omissions.push(policy.scope.paired_scope_summary());
        omissions.extend(policy.scope.omissions.iter().cloned());
        omissions.push("represented rows use the released activation and receipt law with conditional attempts; paired calibration must cover the numerical mesh and actual dispatch and feedback through fixed T/g".into());
        omissions.push("unsearched legal prices, lots and review times have no verified value upper bound".into());
        if observation_only {
            omissions.push("Shadow ranks executable prefixes by calibrated or transported value differences, or by represented differences when no complete payoff range is released. Represented differences leave filtering error untransported".into());
        }
        if comparison.public_shadow_candidate.as_ref() == Some(&candidate.action) {
            omissions.push("Public Shadow choice assumes the modeled root without outstanding exposure. Venue lattice, current request capacity, quantity limits and any released visible-exit limit were checked. Private account eligibility is unknown".into());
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
            unidentified: observation_only || !Artifact::adds_risk(&plan),
        };
        let hash = controller::fingerprint(&(
            ONLINE_POLICY_VERSION, graph.model_version.as_str(), core.sequence,
            &policy.root, &decision, &plan,
        ))?;
        if observation_only {
            return Ok((decision, plan, hash));
        }
        match artifact.readiness(core, information, &decision, &plan, &hash,
            &artifact.identity()?.0, now_ns, false) {
            Ok(readiness) if readiness.admits_send() => {
                return Ok((decision, plan, hash));
            }
            Ok(readiness) => {
                let reason = format!("{}: {}", candidate.action, readiness.refusal());
                policy.root_omissions.borrow_mut().diagnostics.push(reason.clone());
                if refused.is_none() {
                    let mut decision = decision;
                    decision.error_report.omissions.push(reason);
                    let hash = controller::fingerprint(&(hash, &decision.error_report))?;
                    refused = Some((decision, plan, hash));
                }
            }
            Err(reason) => policy.root_omissions.borrow_mut().diagnostics.push(format!("{}: {reason}", candidate.action)),
        }
    }
    refused.ok_or_else(|| "no usable QVI review; protective handling required".into())
}

/// Evaluate all live releases through the same paired Bellman window.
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
    let end = (time + window.seconds).min(runtime.options.end);
    if !window.seconds.is_finite() || end <= time {
        return Err("invalid rooted decision window".into());
    }
    let request_time = server_accounting_time_range(state, now_ns);
    let rooted = artifact.rooted_execution_posterior(state, posterior, request_time)?;
    let mut incremental = rooted.clone();
    incremental.branches.reset_accrued_wealth();
    let scope = artifact.build_action_scope(state, information, &incremental, now_ns)?;
    if scope.bindings.is_empty() {
        return Err(format!("{}: no Core-bound joint root action; {}", qvi::OUTSIDE_SUPPORT, scope.evidence()));
    }
    let mut policy = WindowPolicy {
        artifact,
        runtime,
        contract,
        window,
        end,
        scope: &scope,
        root: artifact.joint_kernel(runtime).state_key(time, &incremental)?,
        forced_review: None,
        track_inventory: runtime.law.path_risk.is_some(),
        prefix_checks: None,
        continuation_budget: Default::default(),
        root_omissions: Default::default(),
    };
    policy.prefix_checks = Some(check_root_prefixes(
        &policy, state, posterior, &incremental, now_ns, request_time, observation_only,
    )?);
    match paired_decision(&policy, state, information, posterior, &incremental, now_ns, observation_only) {
        Ok(decision) => Ok(decision),
        Err(reason) => {
            if qvi::compute_deadline(&reason)
                && let Some((mut decision, plan, hash)) = structural_wait_decision(
                    &policy, state, information, posterior, &rooted, now_ns, &reason,
                )?
            {
                decision.error_report.omissions.extend(policy.root_omissions.into_inner().diagnostics);
                decision.error_report.omissions.extend(scope.omissions.iter().cloned());
                let hash = controller::fingerprint(&(hash, &decision.error_report))?;
                return Ok((decision, plan, hash));
            }
            let mut omissions = policy.root_omissions.into_inner().diagnostics;
            omissions.extend(scope.omissions.iter().cloned());
            // Callers classify the refusal by its text: a support or compute
            // refusal is its constant, optionally followed by ": <where>".
            // Appended diagnostics must not turn either into a model fault.
            let classified = [
                qvi::COMPUTE_DEADLINE, qvi::OUTSIDE_SUPPORT, qvi::TIME_OUTSIDE_SUPPORT,
                qvi::RISK_OUTSIDE_SUPPORT, qvi::CROSSES_UNSUPPORTED,
            ].contains(&reason.as_str());
            if omissions.is_empty() {
                Err(reason)
            } else if classified {
                Err(format!("{reason}: {}", omissions.join(" | ")))
            } else {
                Err(format!("{reason}; {}", omissions.join(" | ")))
            }
        }
    }
}

fn fold_inventory_with_terminal(
    policy: &WindowPolicy<'_>, graph: &qvi::SparseSolution<JointPosterior>,
    boundary_risk: &mut [crate::joint::wealth::ForecastBoundaryRisk], unknown_risk_mass: &mut bool,
    terminal_wealth: &mut Option<Interval>,
) -> Result<(Option<Interval>, Option<Interval>)> {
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
    let mut wealth = Some(zero);
    let terminal = policy.business_end();
    let root = &graph.nodes[graph.root];
    *terminal_wealth = if root.time == terminal {
        Some(super::super::wealth::represented_wealth(root.state.branches.iter())?)
    } else {
        (root.time < terminal).then_some(zero)
    };

    let mut breach = policy.runtime.law.path_risk.as_ref().map(|_| zero);
    for (_, _, index) in order {
        let p = reach[index];
        if p.upper == 0.0 {
            continue;
        }
        let node = &graph.nodes[index];
        if node.actions.is_empty() {
            if node.time < terminal {
                *terminal_wealth = None;
            }

            let resolved = policy.stopped(node.time, &node.state)?;
            if let Some(acc) = wealth {
                let payoff = node.restricted.as_ref().ok_or("missing restricted leaf")?.bounds()?;
                // An unenclosed payoff cannot erase the represented-law point
                // value or the independent path-risk diagnostic.
                wealth = payoff.map(|bound| acc.add(p.mul(bound)?)).transpose()?;
            }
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
        // Same ordered max and same tie rule as SparseBuilder::finish.
        let action = node.actions.iter()
            .filter_map(|a| Some((a, a.restricted.as_ref()?.value)))
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(a, _)| a)
            .ok_or("missing selected inventory continuation")?;
        let weights = &action.edge_weights;
        if weights.len() != action.successors.len() {
            return Err("inconsistent selected observable row".into());
        }
        for (&weight, &child) in weights.iter().zip(&action.successors) {
            let mass = p.mul(weight)?;
            reach[child] = reach[child].add(mass)?;
            if node.time < terminal && let Some(accrued) = *terminal_wealth {
                let next = &graph.nodes[child];
                if next.time == terminal {
                    let at_t = super::super::wealth::represented_wealth(next.state.branches.iter())?;
                    *terminal_wealth = Some(accrued.add(mass.mul(at_t)?)?);
                } else if next.time > terminal {
                    *terminal_wealth = None;
                }
            }
        }
    }
    for item in boundary_risk {
        item.probability = item.probability.map(clamp_probability);
    }
    Ok((wealth, breach.map(clamp_probability)))
}

/// Fold all root alternatives once. Each observable successor uses the same
/// restricted Bellman choice as the wealth comparison. A budget leaf before
/// resolution can still breach even when it has an enclosed cash value.
fn represented_root_risk(
    policy: &WindowPolicy<'_>,
    graph: &qvi::SparseSolution<JointPosterior>,
    uses_window_cuts: bool,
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
            if uses_window_cuts && !continuation_budget.rows.is_empty() {
                let mut normalized = node.state.clone();
                normalized.branches.reset_accrued_wealth();
                if let Some((_, Some(risk))) = continuation_budget.rows.get(&suffix_key(&normalized)?) {
                    event[index] = Some(*risk);
                    continue;
                }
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
            let selected = if uses_window_cuts {
                qvi::restricted_choice(&node.actions)
            } else {
                // The continuation leaf uses node.value, whose trajectory
                // follows the recorded full choice even at an exact tie.
                let id = node.choice.as_ref().ok_or("missing continuation action")?;
                Some(node.actions.iter().find(|action| action.id == *id)
                    .ok_or("continuation choice missing from its solved graph")?)
            };
            event[index] = Some(match selected {
                Some(action) => evaluate(action)?,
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
    /// Compile enclosed suffixes of the actual release seed under the same
    /// post-root policy used by the writer. No Core-bound action at the seed.
    pub(crate) fn compile_paired_continuation(&self) -> Result<Option<BTreeMap<String, PairedSuffix>>> {
        let runtime = &self.joint;
        let window = &runtime.rooted_window;
        let seed = &window.seed;
        let Some(contract) = runtime.exit.as_ref() else { return Ok(None) };
        let scope = ActionScope { source_mode: seed.known_mode, bindings: Default::default(), order: Vec::new(), omissions: Vec::new() };
        let policy = WindowPolicy { artifact: self, runtime, contract, window, end: seed.time, scope: &scope,
            root: (f64::NEG_INFINITY.to_bits(), Vec::new()), forced_review: None,
            track_inventory: runtime.law.path_risk.is_some(), prefix_checks: None,
            continuation_budget: Default::default(), root_omissions: Default::default() };
        if policy.exit().resolved(seed)? { return Ok(None); }
        let mut initial = seed.clone();
        initial.branches.reset_accrued_wealth();
        let graph = match qvi::solve_sparse(&PairedContinuation(&policy), seed.time, &initial, &contract.options) {
            Ok(graph) => graph,
            Err(reason) if qvi::compute_deadline(&reason) || qvi::outside_value_support(&reason)
                || reason == EXIT_TAIL_SCOPE => return Ok(None),
            Err(reason) => return Err(reason),
        };
        // Descendant scores are conditional on wealth accumulated on the way
        // there. Certify each selected key as an independent normalized root.
        // How many states to re-root is a compute budget, not a count: the
        // states every solve here holds together (the first graph and each
        // re-rooted one) stay within the same state capacity one solve has
        // (`options.maximum_states`, sized from the machine's memory).
        let mut table = BTreeMap::new();
        let mut attempted = std::collections::BTreeSet::new();
        let mut spent = graph.nodes.len();
        for (index, node) in graph.nodes.iter().enumerate() {
            if spent >= contract.options.maximum_states { break; }
            if node.actions.is_empty() || policy.exit().resolved(&node.state)? { continue; }
            let mut normalized = node.state.clone();
            normalized.branches.reset_accrued_wealth();
            let key = crate::journal::hex(&suffix_key(&normalized)?);
            if !attempted.insert(key.clone()) { continue; }
            let rerooted;
            let solution = if index == graph.root {
                &graph
            } else {
                rerooted = match qvi::solve_sparse(&PairedContinuation(&policy), normalized.time, &normalized, &contract.options) {
                    Ok(solution) => {
                        spent = spent.saturating_add(solution.nodes.len());
                        solution
                    }
                    Err(reason) if qvi::compute_deadline(&reason) || qvi::outside_value_support(&reason)
                        || reason == EXIT_TAIL_SCOPE => continue,
                    Err(reason) => return Err(reason),
                };
                &rerooted
            };
            let root = &solution.nodes[solution.root];
            let Some(error) = root.error else { continue };
            let incremental = Interval::point(root.value).add(Interval { lower: -error, upper: error })?;
            let represented_risk = if policy.track_inventory {
                let risk = represented_root_risk(&policy, solution, false)?;
                root.choice.as_ref().and_then(|id| risk.get(id)).copied()
            } else { None };
            table.insert(key, PairedSuffix { incremental, represented_risk });
        }
        Ok((!table.is_empty()).then_some(table))
    }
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
            prefix_checks: None,
            continuation_budget: Default::default(),
            root_omissions: Default::default(),
        };
        let options = qvi::SparseOptions {
            end: contract.dispose_until,
            ..window.options.clone()
        };
        let graph = qvi::solve_sparse(&policy, state.time, state, &options)?;
        let root = &graph.nodes[graph.root];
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
            &mut modeled_boundary_risk,
            &mut unknown_risk_mass,
            &mut modeled_wealth_at_terminal,
        )?;
        let mut unsupported_reasons = Vec::new();
        let incremental_bound = value.bounds()?.map(|final_value| final_value.sub(stage.accrued_wealth)).transpose()?;
        if incremental_bound.is_none() {
            unsupported_reasons.push("selected policy lacks a numerical value error bound".into());
        }
        if runtime.law.path_risk.is_none() {
            unsupported_reasons.push("release lacks a path risk contract".into());
        } else if unknown_risk_mass {
            unsupported_reasons.push("incomplete path history or unresolved continuation risk on selected leaves".into());
        }
        let modeled_final_estimate = value.value;
        let incremental_estimate = modeled_final_estimate - super::super::belief_qvi::joint_wealth(state);
        if !modeled_final_estimate.is_finite() || !incremental_estimate.is_finite() {
            return Err("nonfinite forecast final wealth".into());
        }
        Ok(ForecastEndpointValue {
            stage,
            incremental_estimate,
            incremental_bound,
            modeled_final_estimate,
            modeled_boundary_risk: modeled_boundary_risk.into(),
            unsupported_reasons,
            modeled_final_wealth,
            modeled_wealth_at_terminal,
            modeled_disposal_increment: modeled_final_wealth.zip(modeled_wealth_at_terminal)
                .map(|(final_wealth, at_t)| final_wealth.sub(at_t)).transpose()?,
            modeled_path_risk,
        })
    }
}
