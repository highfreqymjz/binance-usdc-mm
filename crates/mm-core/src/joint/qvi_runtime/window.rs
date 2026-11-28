//! One fixed-T/g Bellman window for online decisions and action forecasts.
//!
//! The root compares Core-bound plans up to the next observation or review.
//! All alternatives share the released no-new-risk continuation before T and
//! the fixed disposal law g afterwards. Review timing comes from the kernel's
//! event-aware adaptive clock for each action.
mod expected_wealth;
use super::*;
use super::super::action_domain::{PortfolioLeg, portfolio_distance, portfolio_legs};
use std::collections::BTreeMap;

pub(super) const PAIRED_POLICY_VERSION: &str = "fixed-T-maker-notional-v10";
pub(super) const ONLINE_POLICY_VERSION: &str = "local-maker-notional-v1";

/// Counterfactual dispatch at the review boundary. The release's venue
/// activation and delivery laws run after this local phase change. The
/// delay between the decision and actual attempt is a calibration term.
pub(super) fn ready_attempts(
    artifact: &Artifact,
    runtime: &JointRuntime,
    mut state: JointPosterior,
    mut attempted: impl FnMut(&super::super::belief_qvi::JointCommandIdentity),
) -> Result<JointPosterior> {
    use crate::engine::CommandStatus;
    let identities: Vec<_> = state
        .known_commands
        .iter()
        .map(|c| c.identity.clone())
        .collect();
    for identity in identities {
        let catalog = &runtime.law.catalog[state.known_mode];
        let index = state
            .known_commands
            .iter()
            .position(|c| c.identity == identity)
            .ok_or("forecast command identity disappeared")?;
        let command = &catalog.commands[index];
        if command.status == CommandStatus::Waiting && command.after_ack.is_empty() {
            state = artifact.model.joint_local_execution(
                &runtime.law,
                &state,
                &identity,
                CommandStatus::Prepared,
            )?;
        } else if command.status != CommandStatus::Prepared {
            continue;
        }
        state = artifact.model.joint_local_execution(
            &runtime.law,
            &state,
            &identity,
            CommandStatus::Attempted,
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
    use super::super::parametric::CatalogCommandAction;
    use crate::engine::CommandStatus;
    loop {
        let mode = &runtime.law.catalog[state.known_mode];
        let Some(index) = mode
            .commands
            .iter()
            .enumerate()
            .position(|(index, command)| {
                matches!(
                    command.status,
                    CommandStatus::Prepared | CommandStatus::Waiting
                ) && matches!(
                    command.action,
                    CatalogCommandAction::Post { .. } | CatalogCommandAction::Amend { .. }
                ) && !retained(&state.known_commands[index].identity)
            })
        else {
            return Ok(state);
        };
        let identity = &state.known_commands[index].identity;
        withdrawn(identity);
        state = artifact.model.joint_local_execution(
            &runtime.law,
            &state,
            identity,
            CommandStatus::Abandoned,
        )?;
    }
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
            format!(
                "{}: no valued no-new-risk baseline; protective handling required",
                qvi::COMPUTE_DEADLINE
            )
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
    limit_rules: &'a crate::rules::LimitRules,
    /// Business window end W (<= T).
    end: f64,
    funding_review: Option<f64>,
    scope: &'a ActionScope,
    root: ExitKey,
    /// A single first-arrival row at the post-attempt decision clock.
    prefix_checks: Option<RootPrefixChecks>,
    root_omissions: std::cell::RefCell<RootOmissions>,
    public_forecast_cache: Option<std::sync::Arc<crate::joint::market::PublicForecastCache>>,
    flat_wait_cache: std::sync::OnceLock<Result<Option<FlatWaitCertificate>>>,
}

impl<'a> WindowPolicy<'a> {
    fn kernel(&self) -> JointKernel<'a> {
        let mut kernel = self.artifact.joint_kernel(self.runtime);
        kernel.public_forecast_cache = self.public_forecast_cache.clone();
        kernel
    }
    fn exit(&self) -> JointExitPolicy<'_> {
        JointExitPolicy {
            kernel: self.kernel(),
            artifact: self.artifact,
            contract: self.contract,
            flat_wait_cache: Some(&self.flat_wait_cache),
        }
    }
    fn paired_row(
        &self,
        state: &JointPosterior,
        id: &str,
        flow: bool,
        root: bool,
        review: f64,
    ) -> Result<(qvi::SparseAction<JointPosterior>, f64)> {
        let time = state.time;
        let kernel = self.kernel();
        let next = if flow {
            state.clone()
        } else if root {
            self.scope
                .binding(state.known_mode, id)?
                .successor
                .clone()
                .ok_or("root command lacks Core successor")?
        } else {
            kernel.intervention_successor(state, id)?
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
        let next = withdraw_unsent_maker(
            self.artifact,
            self.runtime,
            next,
            |identity| {
                !state
                    .known_commands
                    .iter()
                    .any(|old| &old.identity == identity)
            },
            |_| {},
        )?;
        let next = ready_attempts(self.artifact, self.runtime, next, |_| {})?;
        let horizon = if time >= self.business_end() {
            self.contract.dispose_until
        } else if root {
            self.end
        } else {
            self.business_end()
        };
        let boundary = self.funding_review.filter(|boundary| *boundary > time)
            .map_or(horizon, |boundary| horizon.min(boundary));
        let until_boundary = boundary - time;
        // Rounding the duration must not advance the modeled row past a
        // fixed authorization, disposal, or Funding boundary.
        let remaining = if time + until_boundary > boundary {
            until_boundary.next_down()
        } else {
            until_boundary
        };
        let duration = kernel.selected_review_duration(time, remaining, &next, held, review)?;
        // Rows are not memoized: a row holds every outcome posterior, and on
        // the b12 window a 256-row memo held 1.4 GB without saving time.
        let row = kernel.wait_action(&next, held, duration)?;
        Ok((row, duration))
    }

    fn paired_menu(&self, state: &JointPosterior, root: bool) -> Result<Vec<String>> {
        let _timer = qvi::profile::stage(qvi::profile::Stage::ActionMenu);
        let kernel = self.kernel();
        let mut menu = Vec::new();
        if root {
            for id in &self.scope.order {
                let binding = self.scope.binding(state.known_mode, id)?;
                menu.push((
                    id.as_str(),
                    binding.successor.is_none(),
                    Artifact::adds_risk(&binding.plan),
                ));
            }
        } else {
            for (id, flow) in kernel.action_candidates(state)? {
                if (flow || self.reference_admits(state, id)?)
                    && kernel.supports_action(state, id)?
                {
                    menu.push((id, flow, false));
                }
            }
            menu.sort_unstable_by_key(|&(id, flow, _)| {
                (!flow, id != self.artifact.baseline_action, id)
            });
        }
        let safe_count = menu.iter().take_while(|row| !row.2).count();
        let mut candidates: Vec<usize> = (0..menu.len()).collect();
        if root {
            let checks = self.prefix_checks.as_ref();
            let usable = |id| checks.is_none_or(|checked| checked.search_first(id));
            let protection = menu
                .iter()
                .take(safe_count)
                .position(|&(id, flow, _)| !flow && usable(id));
            let keep = menu
                .iter()
                .take(safe_count)
                .position(|&(id, flow, _)| flow && id == self.artifact.baseline_action);
            let protection_first = checks.is_none_or(|checked| checked.protection_due);
            let mut counts = [[0; 2]; 2];
            let ranks: Vec<_> = menu
                .iter()
                .map(|&(id, _, maker)| {
                    let blocked = usize::from(!usable(id));
                    let count = &mut counts[blocked][usize::from(maker)];
                    let rank = *count;
                    *count += 1;
                    (blocked, rank, maker)
                })
                .collect();
            // Keep and the first executable protection are the anchors.
            // Interleave eligible protection and Maker actions first. A
            // refused prefix remains a diagnostic row, not an incumbent.
            candidates.sort_unstable_by_key(|&index| {
                let (blocked, rank, maker) = ranks[index];
                let priority = match (Some(index) == protection, Some(index) == keep) {
                    (true, _) => usize::from(!protection_first),
                    (_, true) => usize::from(protection_first),
                    _ => 2 + blocked,
                };
                (priority, rank, maker, index)
            });
        }
        Ok(candidates
            .into_iter()
            .map(|index| menu[index].0.to_owned())
            .collect())
    }

    fn pre_command_review(
        &self,
        state: &JointPosterior,
        remaining: f64,
        flow: &str,
        baseline_review: &mut Option<Result<f64>>,
    ) -> Result<f64> {
        if flow == self.artifact.baseline_action {
            return baseline_review
                .get_or_insert_with(|| self.kernel().review_duration(state, remaining, flow))
                .clone();
        }
        self.kernel().review_duration(state, remaining, flow)
    }

    fn paired_action(
        &self,
        remaining: f64,
        state: &JointPosterior,
        id: &str,
        baseline_review: &mut Option<Result<f64>>,
    ) -> Result<qvi::SparseAction<JointPosterior>> {
        let flow = self.artifact.model.modes[state.known_mode]
            .flows
            .iter()
            .any(|flow| flow.id == id);
        let review_flow = if flow { id } else { &self.artifact.baseline_action };
        let review = self.pre_command_review(state, remaining, review_flow, baseline_review)?;
        self.paired_row(state, id, flow, false, review)
            .map(|(row, _)| row)
    }

    fn business_end(&self) -> f64 {
        self.runtime.options.end
    }

    fn reference_admits(&self, state: &JointPosterior, id: &str) -> Result<bool> {
        use super::super::parametric::{CatalogCommandAction, CatalogOrderRef, TemplateAction};
        let template = self
            .artifact
            .execution
            .as_ref()
            .and_then(|exec| {
                exec.templates
                    .iter()
                    .find(|template| template.mode == state.known_mode && template.action_id == id)
            })
            .ok_or("reference intervention lacks an execution template")?;
        let limits = self.limit_rules;
        for branch in &state.branches {
            let law = &self.runtime.law;
            let inventory_lots = branch.inventory_lots(law)?;
            let (orders, commands) = branch.orders_and_commands(law)?;
            let exit_side = -inventory_lots.signum() as i8;
            let mut required = 0i128;
            for cmd in &template.commands {
                let (side, price, lots, reduce_only) = match &cmd.action {
                    TemplateAction::Cancel { .. } => continue,
                    TemplateAction::Post { side, price, lots } => (*side, price, *lots, false),
                    TemplateAction::Amend { slot, price, total_lots } => {
                        (slot.side, price, *total_lots, false)
                    }
                    TemplateAction::Reduce { side, price, lots } => (*side, price, *lots, true),
                };
                if side != exit_side || lots <= 0 {
                    return Ok(false);
                }
                let Some(quantity) = lots.checked_mul(limits.units.lot) else {
                    return Ok(false);
                };
                let Ok(observed_ticks) = price.at_coordinates(&state.known_coordinates) else {
                    return Ok(false);
                };
                let Ok(physical_ticks) = price.at_coordinates(&branch.state.coordinates) else {
                    return Ok(false);
                };
                // One observable command must freeze one exact venue price
                // in every retained physical branch.
                let Some(price_atoms) = observed_ticks.checked_mul(limits.units.tick) else {
                    return Ok(false);
                };
                if physical_ticks != observed_ticks
                    || limits.check(price_atoms, quantity, reduce_only).is_err()
                {
                    return Ok(false);
                }
                required += i128::from(lots);
            }
            if required == 0 {
                continue;
            }
            for (side, order) in orders {
                if *side == exit_side {
                    required += i128::from(order.remaining_bound());
                }
            }
            for cmd in commands {
                // Active orders already cover amendments that have reached
                // their pending slot. A dependency-blocked amendment has
                // no slot reservation yet and may still add executable lots.
                if cmd.action.side() == exit_side
                    && (matches!(cmd.action.order(), CatalogOrderRef::Absent { .. })
                        || (cmd.status == CommandStatus::Waiting
                            && matches!(cmd.action, CatalogCommandAction::Amend { .. })))
                {
                    required += match cmd.action {
                        CatalogCommandAction::Post { lots, .. }
                        | CatalogCommandAction::Reduce { lots, .. } => i128::from(lots),
                        CatalogCommandAction::Amend { total_lots, .. } => i128::from(total_lots),
                        CatalogCommandAction::Cancel { .. } => 0,
                    };
                }
            }
            if required > i128::from(inventory_lots).abs() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn modeled_disposal_row(
        &self,
        state: &JointPosterior,
    ) -> Result<(String, qvi::SparseAction<JointPosterior>)> {
        let state = withdraw_unsent_maker(
            self.artifact,
            self.runtime,
            state.clone(),
            |_| false,
            |_| {},
        )?;
        let rule = self
            .contract
            .rules
            .iter()
            .find(|rule| rule.mode == state.known_mode)
            .ok_or("fixed exit policy lacks observed execution mode")?;
        self.exit().check_action(&state, &rule.action_id)?;
        let flow = self.artifact.model.modes[state.known_mode]
            .flows
            .iter()
            .any(|flow| flow.id == rule.action_id);
        self.paired_row(
            &state,
            &rule.action_id,
            flow,
            false,
            self.kernel().maximum_review_seconds,
        )
        .map(|(row, _)| (rule.action_id.clone(), row))
    }
}

struct RootActionValue {
    id: String,
    continuation_sha256: Option<String>,
    modeled_continuation: Option<std::sync::Arc<qvi::ModeledContinuation>>,
    estimate: f64,
    bounds: Option<Interval>,
    modeled_maker_notional: Interval,
    represented_maker_notional: Option<Interval>,
    represented_risk: Option<Interval>,
    represented_loss_touch: Option<Interval>,
    latest_flat_time: Option<f64>,
    review_seconds: f64,
}

impl WindowPolicy<'_> {
    fn version(&self) -> Result<String> {
        controller::fingerprint(&(
            "joint-rooted-window-v20",
            self.artifact.time_origin_ns,
            self.artifact.joint_kernel_version(self.runtime)?,
            self.contract,
            self.window.seconds.to_bits(),
            PAIRED_POLICY_VERSION,
            self.end.to_bits(),
            self.funding_review.map(f64::to_bits),
            self.scope.source_mode,
            &self.root,
            &self.scope.bindings,
            &self.scope.omissions,
        ))
    }

    fn refine_root_order(
        &self,
        valued: &[RootActionValue],
        remaining: &mut [String],
        portfolios: &BTreeMap<String, Vec<PortfolioLeg>>,
    ) -> Result<()> {
        let checks = self.prefix_checks.as_ref();
        let usable = |id: &str| checks.is_none_or(|checks| checks.search_first(id));
        let Some(best) = valued
            .iter()
            .filter(|row| usable(&row.id))
            .max_by(|a, b| {
                a.modeled_maker_notional.lower.total_cmp(&b.modeled_maker_notional.lower)
                    .then_with(|| a.estimate.total_cmp(&b.estimate))
            })
        else {
            return Ok(());
        };
        let incumbent = portfolios.get(&best.id).ok_or("valued root portfolio absent")?;
        if incumbent.is_empty() {
            return Ok(());
        }
        let mut nearest = None;
        for (index, id) in remaining.iter().enumerate() {
            if !usable(id) {
                continue;
            }
            let candidate = portfolios.get(id).ok_or("candidate root portfolio absent")?;
            let distance = portfolio_distance(incumbent, candidate);
            if nearest.is_none_or(|(prior, _)| distance < prior) {
                nearest = Some((distance, index));
            }
        }
        if let Some((_, index)) = nearest {
            remaining.swap(0, index);
        }
        Ok(())
    }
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

fn announced_funding_window_start_ms(state: &EngineState, now_ns: u64) -> Option<u64> {
    // Binance documents a 15-second deviation around the advertised time.
    // https://www.binance.com/en/support/faq/detail/360033525031
    const SETTLEMENT_DEVIATION_MS: u64 = 15_000;
    let forecast = state.funding_forecast.as_ref()?;
    let start = forecast.next_funding_ms.checked_sub(SETTLEMENT_DEVIATION_MS)?;
    (forecast.receive_ns <= now_ns && forecast.event_ms < start).then_some(start)
}

fn next_funding_review_ns(state: &EngineState, now_ns: u64, start_ms: u64) -> Option<u64> {
    const ENDPOINT: &str = "/fapi/v1/time";
    let proof = state.authority_sources.get(ENDPOINT)?;
    if state.authority_faults.contains_key(ENDPOINT) || proof.receive_ns > now_ns {
        return None;
    }
    let (earliest, _) = proof.scheduled_exchange_time_range(start_ms)?;
    Some(earliest)
}

fn before_next_funding(state: &EngineState, now_ns: u64) -> impl Fn(u64) -> bool + '_ {
    let start_ms = announced_funding_window_start_ms(state, now_ns);
    let earliest_ns = start_ms.and_then(|start_ms| next_funding_review_ns(state, now_ns, start_ms));
    move |deadline_ns| {
        earliest_ns.is_some_and(|earliest| deadline_ns < earliest)
            || start_ms.is_some_and(|start| {
                server_accounting_time_range(state, deadline_ns)
                    .is_some_and(|range| range.upper_ms < start)
            })
    }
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
    let qualified = pair
        .calibration_error
        .map(|error| numerical.add(error))
        .transpose()?;
    Ok((Some(numerical), qualified))
}

struct RootPrefixCheck {
    refusal: Option<String>,
    /// Public-market feasibility under the flat conditional Shadow scope.
    /// Never a substitute for the missing account prefix qualification.
    public_post: bool,
    has_post: bool,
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
            row.refusal.is_none()
                || row.public_post
                || (self.conditional_public_reference && row.command_free)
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
    let record = core
        .continuous_likelihood
        .as_ref()
        .filter(|r| r.time == current.time);
    let prefix_risk =
        record.and_then(|record| {
            match continuation_bound::verified_prefix_path_risk(
                &policy.kernel(),
                current,
                record,
                &kernel_version,
            ) {
                Ok(risk) => risk,
                Err(reason) => {
                    policy
                        .root_omissions
                        .borrow_mut()
                        .diagnostics
                        .push(format!("prefix path risk: {reason}"));
                    None
                }
            }
        });
    let keep_refusal = core.check_risk(now_ns).err();
    let prefix_breach = prefix_risk.is_some_and(|risk| risk.lower > 0.0);
    let live_orders = core.active_orders().next().is_some();
    let pending_maker = core.pending_commands().any(|(_, intent)| {
        matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
    });
    let outstanding = core.ledger.position != 0
        || live_orders
        || core.pending_commands().next().is_some()
        || core.has_unsettled_terminal_reports()
        || !policy.exit().resolved(current)?;
    let protection_due = (core.protective_cancel_ttl_ns.is_some()
        && (live_orders || pending_maker))
        || (outstanding
            && (prefix_breach
                || core.safety.emergency_reason.is_some()
                || !core.halted.is_empty()
                || keep_refusal.is_some()));
    // A public-only Core starts unreconciled and must stay that way. This
    // assumption is only for no-send comparison at a physically flat model
    // root. Never clear the reconciliation latch or ignore another halt.
    let public_shadow = observation_only
        && core.health.is_none()
        && !outstanding
        && !prefix_breach
        && !protection_due
        && core.public_shadow_halts_clear()
        && core.authority_faults.is_empty()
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
        let checked =
            core.check_evaluation_horizon(now_ns)
                .and_then(|()| market_authority.clone())
                .and_then(|()| {
                    core.official_mark.as_ref().map(|_| ()).ok_or_else(|| {
                        "public Shadow lacks an official mark for exit support".into()
                    })
                });
        match checked {
            Ok(()) => true,
            Err(reason) => {
                policy
                    .root_omissions
                    .borrow_mut()
                    .diagnostics
                    .push(format!("public Shadow prefix: {reason}"));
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
            if !request_time.is_some_and(|time| root_requests_admitted(plan, &core.requests, time))
            {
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
                if !conditional_public_reference
                    && plan.commands.iter().any(|command| match command.action {
                        Action::Post { .. } => !capabilities.post_only,
                        Action::Amend { .. } => !capabilities.amend_loses_priority,
                        _ => false,
                    })
                {
                    return Some("Maker execution capability is unavailable".into());
                }
                if core
                    .config
                    .contract
                    .fee_schedule
                    .as_ref()
                    .is_none_or(|fees| !fees.usable_at(now_ns / 1_000_000))
                {
                    return Some(
                        "eligible signed Maker fee schedule is unavailable at this cut".into(),
                    );
                }
                for command in &plan.commands {
                    let side = match command.action {
                        Action::Post { side, .. } => Some(i64::from(side)),
                        Action::Amend { ref key, .. } => {
                            core.orders.get(&key.id).map(|o| o.order.side)
                        }
                        _ => continue,
                    };
                    let Some(side @ (-1 | 1)) = side else {
                        return Some("Maker command lacks a valid quote side".into());
                    };
                    if !conditional_public_reference && !core.config.mandate.allows_side(side) {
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
        entries.insert(
            id.clone(),
            RootPrefixCheck {
                refusal,
                public_post,
                has_post: plan.commands.iter().any(|command| matches!(command.action, Action::Post { .. })),
                command_free: plan.commands.is_empty(),
            },
        );
    }
    Ok(RootPrefixChecks {
        entries,
        prefix_risk,
        protection_due,
        conditional_public_reference,
    })
}

/// An interval proves strict order only if it lies above the other one.
fn strictly_above(value: Interval, other: Interval) -> bool {
    value.lower > other.upper
}

/// Equal point intervals allow the profit tie-break. Equal-width or
/// overlapping intervals leave the comparison unresolved.
fn ranked_maker_action<'a>(
    candidates: &[(&'a qvi::RootActionComparison, Interval)],
    volume_bound: impl Fn(&qvi::RootActionComparison) -> Option<Interval>,
) -> Option<&'a qvi::RootActionComparison> {
    // A strict winner must have the greatest lower endpoint, with the
    // profit lower endpoint breaking a tie between identical point volumes.
    let mut leader = None::<(&qvi::RootActionComparison, Interval, Interval)>;
    for &(row, profit) in candidates {
        let volume = volume_bound(row)?;
        if leader.is_none_or(|(_, best_volume, best_profit)| {
            volume.lower > best_volume.lower
                || (volume.lower == best_volume.lower && profit.lower > best_profit.lower)
        }) {
            leader = Some((row, volume, profit));
        }
    }
    let (candidate, volume, profit) = leader?;
    candidates.iter().all(|&(other, other_profit)| {
        other.action == candidate.action || volume_bound(other).is_some_and(|other_volume| {
            strictly_above(volume, other_volume)
                || (volume.lower == volume.upper && volume == other_volume
                    && strictly_above(profit, other_profit))
        })
    }).then_some(candidate)
}

/// Join the ledger and forecast at a common mark. Include only the residual
/// physical executions in each branch, since the ledger already includes
/// fills delivered by the private stream or matched to a query.
struct RepresentedExecutionAdjustment {
    mean: Interval,
    support: Interval,
}

fn represented_execution_adjustment(
    artifact: &Artifact,
    core: &EngineState,
    rooted: &JointPosterior,
    now_ns: u64,
) -> Result<Option<RepresentedExecutionAdjustment>> {
    let Ok(health) = core.reconciled(now_ns) else {
        return Ok(None);
    };
    if !core.position_confirmed
        || now_ns >= health.private_valid_until_ns
        || core.has_unsettled_terminal_reports()
        || !rooted.terminal_claims.is_empty()
    {
        return Ok(None);
    }

    let Some(opening) = core.committed_operating_opening(now_ns) else {
        return Ok(None);
    };
    let atom_bounds = |value| {
        let bound = crate::risk::integer_interval(value);
        Interval { lower: bound.lower, upper: bound.upper }
    };
    let contract = &core.config.contract;
    let money_scale = atom_bounds(10_i128.pow(u32::from(contract.money_decimals)));
    let multiplier = contract.notional_multiplier()?;
    let booked_inventory = core.ledger.position;
    let mark = if let (Some(official), Some(model)) = (&core.official_mark, &artifact.joint.mark_wealth)
        && official.price_atoms == health.mark_price
        && official.receive_ns <= now_ns
        && let Some(&known) = rooted.known_coordinates.get(model.mark_axis)
        && known.is_finite()
        && known > 0.0
    {
        let tick = contract.units().tick;
        if known == official.price_atoms as f64 / tick as f64 {
            let represented_mark = Interval::point(known).mul(atom_bounds(i128::from(tick)))?;
            Some((model.mark_axis, known, represented_mark, official.price_atoms))
        } else {
            None
        }
    } else {
        None
    };
    let zero = Interval::point(0.0);
    let mark_adjustment = if booked_inventory == 0 {
        zero
    } else {
        let Some((_, _, represented, official)) = mark else {
            return Ok(None);
        };
        let exposure = i128::from(booked_inventory)
            .checked_mul(multiplier)
            .ok_or("booked mark exposure overflow")?;
        represented.sub(atom_bounds(i128::from(official)))?.mul(atom_bounds(exposure))?
    };
    let mut weighted_fills = zero;
    let mut total_mass = zero;
    let mut fill_support: Option<Interval> = None;
    for branch in &rooted.branches {
        if branch.mass == 0.0 {
            continue;
        }
        let physical_inventory = branch.physical_quantity(&artifact.joint.law)?;
        let mut inventory = booked_inventory;
        let mut fills = zero;
        let mut has_unbooked_fills = false;
        let complete = branch.visit_unbooked_fills(|time, side, quantity, price, liquidity| {
            use crate::joint::wealth::Liquidity;
            let (Some((_, _, represented, _)), Some(price), Some(liquidity), Some(fees)) =
                (mark, price, liquidity, &contract.fee_schedule)
            else {
                return Ok(false);
            };
            let occurred_ns = artifact.model_deadline_ns(time)?;
            // Branch merging retains the earliest represented occurrence.
            // Bound fees from that instant through the entire root cut.
            let lower_ns = occurred_ns.saturating_sub(1);
            if lower_ns < opening.completed_ns || lower_ns > now_ns
                || !fees.usable_at(lower_ns / 1_000_000)
                || !fees.usable_at(now_ns / 1_000_000)
            {
                return Ok(false);
            }
            let rate = match liquidity {
                Liquidity::Maker => fees.maker_fee_millibp,
                Liquidity::Taker => fees.taker_fee_millibp,
            };
            let signed_quantity = i64::from(side)
                .checked_mul(quantity)
                .ok_or("unbooked fill quantity overflow")?;
            inventory = inventory.checked_add(signed_quantity)
                .ok_or("unbooked position overflow")?;
            let exposure = i128::from(signed_quantity).checked_mul(multiplier)
                .ok_or("unbooked fill exposure overflow")?;
            let gross = represented.sub(atom_bounds(i128::from(price)))?.mul(atom_bounds(exposure))?;
            let fee = atom_bounds(contract.execution_fee_magnitude_upper(
                price, quantity, rate, fees.rounding_scale,
            )?).upper;
            let fee = if rate < 0 {
                Interval { lower: -fee, upper: 0.0 }
            } else {
                Interval { lower: 0.0, upper: fee }
            };
            fills = fills.add(gross.sub(fee)?)?;
            has_unbooked_fills = true;
            Ok(true)
        })?;
        if !complete || inventory != physical_inventory
            || (booked_inventory != 0 || has_unbooked_fills) && mark.is_some_and(|(axis, known, _, _)| {
                branch.state.coordinates.get(axis) != Some(&known)
                    || branch.covariance.as_ref().is_some_and(|cov| cov.axes.contains(&axis))
            })
        {
            return Ok(None);
        }
        let weight = Interval::point(branch.mass);
        weighted_fills = weighted_fills.add(weight.mul(fills)?)?;
        total_mass = total_mass.add(weight)?;
        fill_support = Some(match fill_support {
            Some(support) => Interval {
                lower: support.lower.min(fills.lower),
                upper: support.upper.max(fills.upper),
            },
            None => fills,
        });
    }
    let Some(fill_support) = fill_support else {
        return Ok(None);
    };
    Ok(Some(RepresentedExecutionAdjustment {
        mean: mark_adjustment.add(weighted_fills.div_positive(total_mass)?)?
            .div_positive(money_scale)?,
        support: mark_adjustment.add(fill_support)?.div_positive(money_scale)?,
    }))
}

fn represented_operating_prefix(
    artifact: &Artifact,
    core: &EngineState,
    rooted: &JointPosterior,
    now_ns: u64,
    booked: i128,
) -> Result<Option<RepresentedExecutionAdjustment>> {
    let Some(adjustment) = represented_execution_adjustment(artifact, core, rooted, now_ns)? else {
        return Ok(None);
    };
    let booked = crate::risk::integer_interval(booked);
    let booked = Interval { lower: booked.lower, upper: booked.upper }
        .div_positive(Interval::point(10_f64.powi(i32::from(crate::RESIDUAL_DECIMALS))))?;
    Ok(Some(RepresentedExecutionAdjustment {
        mean: booked.add(adjustment.mean)?,
        support: booked.add(adjustment.support)?,
    }))
}

fn operating_money_bounds(core: &EngineState, lower: i128, upper: i128) -> Result<Interval> {
    let lower = crate::risk::integer_interval(lower).lower;
    let upper = crate::risk::integer_interval(upper).upper;
    let scale = crate::risk::integer_interval(10_i128.pow(u32::from(core.config.contract.money_decimals)));
    Interval { lower, upper }.div_positive(Interval { lower: scale.lower, upper: scale.upper })
}

fn off_ledger_cash_bounds(core: &EngineState) -> Result<Option<Interval>> {
    core.config.mandate.economic_limits.and_then(|limits| limits.off_ledger_cash)
        .map(|cash| operating_money_bounds(core, cash.lower_atoms, cash.upper_atoms))
        .transpose()
}

pub(super) fn check_operating_profit_offset(
    artifact: &Artifact,
    core: &EngineState,
    rooted: &JointPosterior,
    now_ns: u64,
    claimed: Interval,
) -> Result<()> {
    let booked = core.booked_operating_wealth_change_18(now_ns)?;
    let exact = core.joint_control_budget()?.is_some_and(|budget| budget.posterior_tv_upper == 0.0);
    let expected = if let (true, Some(booked), Some(cash)) = (exact, booked, off_ledger_cash_bounds(core)?) {
        represented_operating_prefix(artifact, core, rooted, now_ns, booked)?
            .map(|prefix| prefix.support.add(cash)).transpose()?
    } else {
        None
    };
    if expected != Some(claimed) {
        return Err("continuation profit offset differs from the Trader wealth cut".into());
    }
    Ok(())
}

pub(super) fn check_commitment_funding(
    artifact: &Artifact,
    core: &EngineState,
    rooted: &JointPosterior,
    now_ns: u64,
    plan: &Plan,
    graph: &qvi::ModeledContinuation,
) -> Result<()> {
    let contract = artifact.validate_joint_exit_contract(&artifact.joint)?;
    // Commitment integration has already required every leaf to settle or
    // enter a certified flat wait. Recover the latest such time from the graph.
    let root = graph.nodes.first().ok_or("continuation commitments lack a root node")?;
    let latest_flat = graph.nodes.iter().filter(|node| node.successors.is_empty())
        .map(|node| node.model_time).max_by(f64::total_cmp)
        .ok_or("continuation commitments lack a terminal node")?;
    if root.value.latest_flat_time != Some(latest_flat) || latest_flat > contract.dispose_until {
        return Err("continuation commitments differ from the authorized closure clock".into());
    }
    let before = before_next_funding(core, now_ns);
    if before(artifact.model_deadline_ns(contract.dispose_until)?)
        || artifact.model_deadline_ns(latest_flat.next_up()).is_ok_and(before)
    {
        return Ok(());
    }
    let exit = JointExitPolicy {
        artifact,
        contract,
        kernel: artifact.joint_kernel(&artifact.joint),
        flat_wait_cache: None,
    };
    if plan.commands.is_empty() && continuation_bound::core_has_no_exit_targets(core, now_ns)
        && continuation_bound::flat_wait_wealth(&exit, rooted)?.is_some()
    {
        return Ok(());
    }
    Err("continuation commitments lack Funding coverage at the Trader cut".into())
}

/// Rank against an executable reference under the same continuation class,
/// joint kernel, absolute T and disposal g.
fn root_comparison(
    policy: &WindowPolicy<'_>,
    core: &EngineState,
    current: &JointPosterior,
    rooted: &JointPosterior,
    rows: &[RootActionValue],
    now_ns: u64,
) -> Result<qvi::RootComparison> {
    use super::super::control::Action;
    let artifact = policy.artifact;
    let policy_sha256 = artifact.paired_policy_identity()?;
    let prefixes = policy
        .prefix_checks
        .as_ref()
        .ok_or("paired decision lacks checked root prefixes")?;
    let RootPrefixChecks {
        prefix_risk,
        protection_due,
        ..
    } = prefixes;
    let (prefix_risk, protection_due) = (*prefix_risk, *protection_due);
    let budget = match core.joint_control_budget() {
        Ok(budget) => budget,
        Err(reason) => {
            policy
                .root_omissions
                .borrow_mut()
                .diagnostics
                .push(format!("root posterior budget: {reason}"));
            None
        }
    };
    let booked_operating_wealth_change_18 = match core.booked_operating_wealth_change_18(now_ns) {
        Ok(wealth) => wealth,
        Err(reason) => {
            policy.root_omissions.borrow_mut().diagnostics.push(format!(
                "booked operating wealth change unavailable: {reason}",
            ));
            None
        }
    };
    let core_has_no_exit_targets = continuation_bound::core_has_no_exit_targets(core, now_ns);
    let exact_root = budget.is_some_and(|budget| budget.posterior_tv_upper == 0.0);
    let flat_wealth = if budget.is_some() && core_has_no_exit_targets {
        continuation_bound::flat_wait_wealth(&policy.exit(), rooted).ok().flatten()
    } else {
        None
    };
    let (represented_operating_prefix, represented_operating_support) = match booked_operating_wealth_change_18 {
        Some(booked) if exact_root && (flat_wealth.is_some() || rows.iter().any(|row| row.bounds.is_some())) => {
            match represented_operating_prefix(artifact, core, rooted, now_ns, booked) {
                Ok(Some(prefix)) => (Some(prefix.mean), Some(prefix.support)),
                Ok(None) => {
                    policy.root_omissions.borrow_mut().diagnostics.push(
                        "operating wealth prefix has unresolved execution, mark or fee evidence".into(),
                    );
                    (None, None)
                }
                Err(reason) => {
                    policy.root_omissions.borrow_mut().diagnostics
                        .push(format!("operating wealth prefix: {reason}"));
                    (None, None)
                }
            }
        }
        _ => (None, None),
    };
    let operating_limits = core.config.mandate.economic_limits;
    let operating_profit_floor = operating_limits
        .map(|limits| {
            let floor = limits.minimum_net_profit_atoms;
            operating_money_bounds(core, floor, floor)
        })
        .transpose()?;
    let off_ledger_cash = off_ledger_cash_bounds(core)?;
    let represented_operating_profit_offset = represented_operating_support.zip(off_ledger_cash)
        .map(|(prefix, cash)| prefix.add(cash))
        .transpose()?;
    // Both arms share the authorization bounds. Their cash can differ
    // with the action, so subtract the full interval rather than cancelling it.
    let off_ledger_delta = off_ledger_cash
        .map(|cash| cash.sub(cash))
        .transpose()?;
    let [flat_path_risk, flat_loss_touch] = if core_has_no_exit_targets
        && current.known_mode == rooted.known_mode
        && current.known_coordinates == rooted.known_coordinates
    {
        match continuation_bound::flat_path_risk_bounds(&policy.exit(), core, current) {
            Ok(risk) => risk,
            Err(reason) => {
                policy
                    .root_omissions
                    .borrow_mut()
                    .diagnostics
                    .push(format!("command-free path risk: {reason}"));
                [None; 2]
            }
        }
    } else {
        [None; 2]
    };
    // Without a prospective settlement law, the time and exposure
    // certificates must establish that every funding cash flow is zero
    // through the end of this continuation.
    let disposal_deadline_ns = artifact.model_deadline_ns(policy.contract.dispose_until)?;
    let ends_before_funding = before_next_funding(core, now_ns);
    let funding_excluded = ends_before_funding(disposal_deadline_ns);
    let funding_covered = |row: &RootActionValue, plan: &Plan| {
        funding_excluded
            || (flat_wealth.is_some() && plan.commands.is_empty())
            || (exact_root
                && row.latest_flat_time.is_some_and(|time| {
                    artifact.model_deadline_ns(time.next_up()).is_ok_and(&ends_before_funding)
                }))
    };
    let mut candidates = Vec::new();
    let mut action_ids = std::collections::BTreeSet::new();
    for row in rows {
        let id = row.id.as_str();
        if id.is_empty() || !action_ids.insert(id) || !row.estimate.is_finite() {
            return Err("invalid decision candidate report".into());
        }
        let binding = policy.scope.binding(rooted.known_mode, id)?;
        let plan = binding.plan.clone();

        let adds_risk = Artifact::adds_risk(&plan);
        let checked = prefixes
            .entries
            .get(id)
            .ok_or("valued row lacks a checked Core prefix")?;
        let prefix_risk_refusal = checked.refusal.clone();
        // First hits are absorbing. A verified breach in the causal prefix
        // bounds every continuation, even if none of its future risk is known.
        let same_policy_path_risk = plan
            .commands
            .is_empty()
            .then_some(flat_path_risk)
            .flatten()
            .or_else(|| {
                prefix_risk
                    .filter(|risk| risk.lower > 0.0)
                    .map(|risk| Interval {
                        lower: risk.lower,
                        upper: 1.0,
                    })
            });
        let flat_bound = if plan.commands.is_empty() { flat_wealth } else { None };
        // The command-free closure encloses every represented path, even when
        // the first-arrival mesh cannot qualify a particular receipt time.
        let represented_wealth_change = row.bounds.or(flat_bound);
        let funding_covered_for_plan = funding_covered(row, &plan);
        if !funding_covered_for_plan {
            policy.root_omissions.borrow_mut().diagnostics.push(format!(
                "{}: the continuation may have unsettled funding through disposal",
                row.id,
            ));
        }
        let conditioned_loss_touch = match (flat_bound, flat_loss_touch) {
            (Some(_), Some(loss_touch)) => Some(loss_touch),
            _ if funding_covered_for_plan => row.represented_loss_touch
                .zip(budget)
                .map(|(loss, budget)| budget.transport_probability(loss))
                .transpose()?,
            _ => None,
        };
        let represented_operating_wealth_change = if funding_covered_for_plan {
            represented_operating_prefix.zip(represented_wealth_change)
                .map(|(booked, continuation)| booked.add(continuation))
                .transpose()?
        } else {
            None
        };
        let represented_operating_profit_margin = represented_operating_wealth_change
            .zip(operating_profit_floor)
            .map(|(wealth, floor)| wealth.sub(floor))
            .transpose()?;
        let represented_adjusted_profit_margin = represented_operating_profit_margin
            .zip(off_ledger_cash)
            .map(|(margin, cash)| margin.add(cash))
            .transpose()?;
        let conditioned_maker_notional = match budget {
            Some(budget) if flat_bound.is_some() => {
                let zero = Interval::point(0.0);
                Some(budget.transport_value(zero, zero)?)
            }
            Some(budget) if budget.posterior_tv_upper == 0.0 => {
                row.represented_maker_notional
            }
            _ => None,
        };
        candidates.push((row, adds_risk, funding_covered_for_plan, qvi::RootActionComparison {
            action: row.id.clone(),
            continuation_sha256: row.continuation_sha256.clone(),
            modeled_continuation: row.modeled_continuation.clone(),
            represented_operating_profit_offset: funding_covered_for_plan
                .then_some(represented_operating_profit_offset).flatten(),
            represented_commitments: None,
            plan,
            review_seconds: row.review_seconds,
            model_value: row.estimate,
            modeled_maker_notional: row.modeled_maker_notional,
            represented_wealth_change,
            represented_operating_wealth_change,
            represented_operating_profit_margin,
            represented_adjusted_profit_margin,
            represented_maker_notional: row.represented_maker_notional,
            conditioned_maker_notional,
            represented_delta: None,
            numerical_delta: None,
            qualified_delta: None,
            statistical_report: None,
            calibration_error: None,
            paired_coordinates: None,
            paired_payoff_range: None,
            represented_path_risk: row.represented_risk,
            represented_loss_touch: row.represented_loss_touch,
            conditioned_loss_touch,
            same_policy_path_risk,
            prefix_risk_refusal,
        }));
    }
    // Rank executable no-new-risk candidates first. Without one, a modeled
    // command-free review can provide diagnostics but cannot qualify a pair.
    let mut baseline = None;
    let mut baseline_key = None;
    for (index, (row, risk, funding_covered, candidate)) in candidates.iter().enumerate() {
        if *risk {
            continue;
        }
        let protective = candidate
            .plan
            .commands
            .iter()
            .any(|c| matches!(c.action, Action::Cancel { .. } | Action::Reduce { .. }));
        let legal = candidate.prefix_risk_refusal.is_none();
        if !legal && protective {
            continue;
        }
        let lower = candidate.represented_wealth_change
            .filter(|_| *funding_covered)
            .map(|bound| bound.lower);
        let key = (
            legal,
            protection_due && protective,
            lower.is_some(),
            lower.unwrap_or(row.estimate),
            row.id == artifact.baseline_action,
        );
        let improves =
            baseline_key
                .as_ref()
                .is_none_or(|&(legal, protects, bounded, score, default)| {
                    key.0
                        .cmp(&legal)
                        .then(key.1.cmp(&protects))
                        .then(key.2.cmp(&bounded))
                        .then(key.3.total_cmp(&score))
                        .then(key.4.cmp(&default))
                        .is_gt()
                });
        if improves {
            baseline = Some(index);
            baseline_key = Some(key);
        }
    }
    let baseline = baseline.ok_or_else(|| policy.root_omissions.borrow().missing_baseline())?;
    let (baseline_row, _, baseline_funding_covered, baseline_comparison) = &candidates[baseline];
    let baseline_executable = baseline_comparison.prefix_risk_refusal.is_none();
    let baseline_id = baseline_row.id.clone();
    let baseline_interval = baseline_comparison.represented_wealth_change;
    let baseline_funding_covered = *baseline_funding_covered;
    for (index, (row, _, funding_covered, candidate)) in candidates.iter_mut().enumerate() {
        if index == baseline {
            candidate.represented_delta = Some(Interval::point(0.0));
            candidate.numerical_delta = Some(Interval::point(0.0));
            continue;
        }
        candidate.represented_delta = candidate
            .represented_wealth_change
            .zip(baseline_interval)
            .map(|(value, reference)| value.sub(reference))
            .transpose()?;
        if !baseline_funding_covered || !*funding_covered {
            policy.root_omissions.borrow_mut().diagnostics.push(format!(
                "{} vs {baseline_id}: paired profit lacks funding coverage through disposal",
                candidate.action,
            ));
            continue;
        }
        let pair =
            artifact
                .action_evidence_summaries
                .iter()
                .find_map(|summary| {
                    if summary.mode != rooted.known_mode
                        || summary.valid_from_ns > now_ns
                        || summary.valid_until_ns < artifact.expires_ns
                    {
                        return None;
                    }
                    summary
                        .comparisons
                        .iter()
                        .find(|pair| {
                            pair.policy_sha256 == policy_sha256
                                && pair.candidate == row.id
                                && pair.baseline == baseline_id
                                && pair.coordinates.len() == rooted.known_coordinates.len()
                                && pair.coordinates.iter().zip(&rooted.known_coordinates).all(
                                    |(interval, x)| interval.lower <= *x && *x <= interval.upper,
                                )
                        })
                        .map(|pair| (summary, pair))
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
        let (numerical, calibrated) = paired_value_bound(
            candidate.represented_delta,
            budget,
            pair.map(|(_, pair)| pair),
        )?;
        candidate.numerical_delta = numerical;
        candidate.qualified_delta = calibrated
            .map(|value| value.add(off_ledger_delta.unwrap_or(Interval::point(0.0))))
            .transpose()?;
        let unavailable = match (
            candidate.represented_delta,
            budget,
            candidate.numerical_delta,
        ) {
            (None, _, _) => Some("no enclosed continuation for both sides through T/g"),
            (_, None, _) => Some("conditioned root posterior error bound unavailable"),
            (_, Some(_), None) if candidate.paired_payoff_range.is_none() => Some(
                "posterior transport requires a complete paired payoff range covering omitted states",
            ),
            (_, Some(_), None) => {
                Some("represented wealth difference conflicts with the released payoff range")
            }
            _ => None,
        };
        if let Some(reason) = unavailable {
            policy
                .root_omissions
                .borrow_mut()
                .diagnostics
                .push(format!("{} vs {baseline_id}: {reason}", candidate.action));
        }
    }
    let public_shadow_candidate =
        if !baseline_executable && candidates[baseline].3.plan.commands.is_empty() {
            let operating_limits = core.config.mandate.economic_limits;
            let reference = &candidates[baseline].3;
            let mut shadow = candidates.iter().filter_map(|(_, _, _, candidate)| {
                let profit = candidate.qualified_delta.filter(|delta| delta.lower >= 0.0)?;
                let public_post = prefixes.entries.get(&candidate.action)
                    .is_some_and(|checked| checked.public_post);
                if !public_post
                    || candidate.represented_path_risk.is_some_and(|risk| risk.lower > 0.0)
                {
                    return None;
                }
                if operating_limits.is_some() && !candidate.meets_modeled_loss_limit(operating_limits) {
                    policy.root_omissions.borrow_mut().diagnostics.push(format!(
                        "{}: conditional Shadow loss-touch bound does not establish the configured limit",
                        candidate.action,
                    ));
                    return None;
                }
                Some((candidate, profit))
            }).collect::<Vec<_>>();
            if operating_limits.is_none() || reference.meets_modeled_loss_limit(operating_limits) {
                shadow.push((reference, Interval::point(0.0)));
            }
            ranked_maker_action(&shadow, |row| row.represented_maker_notional)
                .filter(|row| row.action != reference.action)
                .map(|row| row.action.clone())
        } else {
            None
        };
    Ok(qvi::RootComparison {
        baseline: baseline_id,
        booked_operating_wealth_change_18,
        operating_opening_sha256: core.committed_operating_opening_sha256(now_ns)?,
        public_shadow_candidate,
        posterior_budget: budget,
        checked_post_actions: prefixes.entries.iter()
            .filter(|(_, checked)| checked.has_post && (checked.refusal.is_none() || checked.public_post))
            .map(|(id, _)| id.clone())
            .collect(),
        conditional_public_reference: prefixes.conditional_public_reference,
        protection_due,
        policy_sha256,
        candidates: candidates
            .into_iter()
            .map(|(_, _, _, candidate)| candidate)
            .collect(),
    })
}

pub(super) type RootDecision = (qvi::Decision, Plan, String, ReadinessCertificate);

fn paired_decision(
    policy: &WindowPolicy<'_>,
    core: &EngineState,
    information: &qvi::State,
    current: &JointPosterior,
    rooted: &JointPosterior,
    now_ns: u64,
    observation_only: bool,
    artifact_hash: &str,
) -> Result<RootDecision> {
    let mut rows = Vec::new();
    let mut menu = policy.paired_menu(rooted, true)?;
    let portfolios = menu.iter().map(|id| {
        let plan = policy.scope.plan(rooted.known_mode, id)?;
        Ok((id.clone(), portfolio_legs(plan)))
    }).collect::<Result<BTreeMap<_, _>>>()?;
    let remaining = policy.end - rooted.time;
    let mut baseline_review = None;
    let mut closed_outcomes = expected_wealth::ClosedOutcomes::default();
    while !menu.is_empty() && rows.len() < policy.window.options.maximum_actions {
        if qvi::check_decision_cancellation().is_err() {
            break;
        }
        policy.refine_root_order(&rows, &mut menu, &portfolios)?;
        let id = menu.remove(0);
        let flow = policy
            .scope
            .binding(rooted.known_mode, &id)?
            .successor
            .is_none();
        let held = if flow {
            id.as_str()
        } else {
            &policy.artifact.baseline_action
        };
        let mut evaluate = || -> Result<_> {
            let base = policy.pre_command_review(rooted, remaining, held, &mut baseline_review)?;
            let (row, review_seconds) =
                policy.paired_row(rooted, &id, flow, true, base)?;
            let result = expected_wealth::evaluate(policy, rooted, &id, row, &mut closed_outcomes)?;
            Ok((result, review_seconds))
        };
        match evaluate() {
            Ok((evaluated, review_seconds)) => {
                let result = evaluated.value;
                result.wealth.validate()?;
                let has_value_bounds = result.has_value_bounds();
                if !has_value_bounds {
                    policy.root_omissions.borrow_mut().diagnostics.push(format!(
                        "{id}: unresolved continuation mass {:?}, wealth bounds unavailable with unresolved transition error {}",
                        result.approximated_mass, result.transition_error_unresolved));
                }
                rows.push(RootActionValue {
                    id,
                    estimate: result.wealth.lower * 0.5 + result.wealth.upper * 0.5,
                    bounds: has_value_bounds.then_some(result.wealth),
                    modeled_maker_notional: result.maker_notional,
                    represented_maker_notional: result.maker_notional_bound(),
                    represented_risk: result.risk,
                    represented_loss_touch: result.loss_touch,
                    latest_flat_time: result.latest_flat_time(),
                    review_seconds,
                    continuation_sha256: Some(evaluated.sha256),
                    modeled_continuation: Some(evaluated.graph),
                });
            }
            Err(reason) => policy
                .root_omissions
                .borrow_mut()
                .record_action(&id, &reason),
        }
    }
    if !menu.is_empty() {
        policy
            .root_omissions
            .borrow_mut()
            .diagnostics
            .push(format!("unvalued root alternatives: {}", menu.join(", ")));
    }
    let comparison = root_comparison(policy, core, current, rooted, &rows, now_ns)?;
    let artifact = policy.artifact;
    let baseline = comparison.candidates.iter()
        .find(|candidate| candidate.action == comparison.baseline)
        .ok_or("root comparison lost its baseline")?;
    let executable_baseline = baseline.prefix_risk_refusal.is_none();
    let operating_limits = core.config.mandate.economic_limits;
    let mut ranked = Vec::new();
    if executable_baseline {
        ranked.push((baseline, Interval::point(0.0)));
    }
    for candidate in &comparison.candidates {
        if candidate.action == comparison.baseline
            || observation_only && (!executable_baseline || comparison.protection_due)
        {
            continue;
        }
        if Artifact::adds_risk(&candidate.plan) && !candidate.meets_modeled_loss_limit(operating_limits) {
            policy.root_omissions.borrow_mut().diagnostics.push(format!(
                "{}: modeled loss-touch bound does not establish the authorized limit",
                candidate.action,
            ));
        }
        if comparison.eligible_improvement(candidate, operating_limits).is_some()
            && let Some(profit) = candidate.qualified_delta
        {
            ranked.push((candidate, profit));
        }
    }
    let selectable = ranked.iter().map(|(candidate, _)| candidate.action.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    let winner = ranked_maker_action(&ranked, |row| row.conditioned_maker_notional);
    if ranked.len() > 1
        && ranked.iter().any(|(row, _)| row.conditioned_maker_notional.is_none())
    {
        policy.root_omissions.borrow_mut().diagnostics
            .push("Maker notional ranking has no bound at the conditioned root".into());
    } else if winner.is_none() && ranked.len() > 1 {
        policy.root_omissions.borrow_mut().diagnostics
            .push("Maker notional or the profit tie-break is unresolved; retaining the baseline".into());
    }
    let shadow = comparison.public_shadow_candidate.as_ref().filter(|_| observation_only)
        .and_then(|id| comparison.candidates.iter().find(|row| &row.action == id));
    let chosen = winner.or(shadow);
    let candidates = chosen.into_iter().chain(
        (chosen.is_none_or(|candidate| candidate.action != baseline.action)).then_some(baseline)
    );
    let mut refused = None;
    let policy_version = policy.version()?;
    let posterior_hash = controller::fingerprint(current)?;
    for candidate in candidates {
        let advantage = comparison.eligible_improvement(candidate, operating_limits);
        let action = candidate.action.as_str();
        let choice = if policy
            .scope
            .binding(rooted.known_mode, action)?
            .successor
            .is_none()
        {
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
        omissions.push("only newly selected Maker and eligible protective commands attempt at the modeled decision boundary; in-flight venue activation and receipts retain the released joint law".into());
        omissions.push("represented rows use the released activation and receipt law with conditional attempts; paired calibration must cover the numerical mesh and actual dispatch and feedback through fixed T/g".into());
        omissions.push(
            "unsearched legal prices, lots and review times have no verified value upper bound"
                .into(),
        );
        if observation_only {
            omissions.push("Shadow uses the same calibrated and transported economic qualification as Real. A candidate without a complete payoff range is not eligible".into());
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
        let mut selected_comparison = comparison.clone();
        for row in &mut selected_comparison.candidates {
            if row.action == candidate.action {
                row.represented_commitments = row.integrate_represented_commitments()?;
            } else {
                row.modeled_continuation = None;
            }
        }
        let report = qvi::DecisionErrorReport {
            chosen_candidate: comparable.then(|| candidate.action.clone()),
            full_horizon_path_risk: candidate.same_policy_path_risk,
            root_comparison: Some(selected_comparison),
            omissions,
        };
        let plan = candidate.plan.clone();
        let decision = qvi::Decision {
            time: rooted.time,
            state: information.clone(),
            choice,
            value: candidate.model_value,
            continuation_value: baseline.model_value,
            advantage,
            next_review,
            error_report: report,
            unidentified: observation_only || !Artifact::adds_risk(&plan),
        };
        let hash = controller::fingerprint(&(
            ONLINE_POLICY_VERSION,
            &policy_version,
            core.sequence,
            &policy.root,
            &decision,
            &plan,
        ))?;
        match artifact.readiness(
            core,
            &posterior_hash,
            &decision,
            &plan,
            &hash,
            artifact_hash,
            now_ns,
            observation_only,
        ) {
            Ok(readiness) if observation_only || readiness.admits_send() => {
                return Ok((decision, plan, hash, readiness));
            }
            Ok(mut readiness) => {
                let reason = format!("{}: {}", candidate.action, readiness.refusal());
                policy
                    .root_omissions
                    .borrow_mut()
                    .diagnostics
                    .push(reason.clone());
                if refused.is_none() {
                    let mut decision = decision;
                    decision.error_report.omissions.push(reason);
                    let hash = controller::fingerprint(&(hash, &decision.error_report))?;
                    readiness.candidate_hash = feedback_candidate_hash(
                        &decision, &plan, &hash, core.feedback_cancel_ttl_ns,
                    )?;
                    refused = Some((decision, plan, hash, readiness));
                }
            }
            Err(reason) if observation_only => return Err(reason),
            Err(reason) => policy
                .root_omissions
                .borrow_mut()
                .diagnostics
                .push(format!("{}: {reason}", candidate.action)),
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
    artifact_hash: &str,
) -> Result<RootDecision> {
    let runtime = &artifact.joint;
    let window = &runtime.rooted_window;
    if runtime.options.end != artifact.model_time(artifact.expires_ns)?
        || time >= runtime.options.end
        || posterior.time != time
    {
        return Err("joint Bellman state violates fixed absolute T".into());
    }
    let contract = artifact.validate_joint_exit_contract(runtime)?;
    let end = artifact.decision_window_end(time)?;
    let funding_review = announced_funding_window_start_ms(state, now_ns)
        .and_then(|start_ms| next_funding_review_ns(state, now_ns, start_ms))
        .and_then(|earliest| earliest.checked_sub(1))
        .filter(|before| *before > now_ns)
        .and_then(|before| {
            let projected = artifact.model_time(before).ok()?;
            // Trader schedules at the ceiling of the model instant. If the
            // projection rounded up, use the next lower representable instant.
            let boundary = if artifact.model_deadline_ns(projected).ok()? > before {
                projected.next_down()
            } else {
                projected
            };
            (artifact.model_deadline_ns(boundary).ok()? <= before).then_some(boundary)
        })
        .filter(|boundary| time < *boundary && *boundary < contract.dispose_until);
    let request_time = server_accounting_time_range(state, now_ns);
    let incremental = artifact.economic_forecast_root(state, posterior, request_time)?;
    let scope = artifact.build_action_scope(state, information, &incremental, now_ns)?;
    if scope.bindings.is_empty() {
        return Err(format!(
            "{}: no Core-bound joint root action; {}",
            qvi::OUTSIDE_SUPPORT,
            scope.evidence()
        ));
    }
    let mut policy = WindowPolicy {
        artifact,
        runtime,
        contract,
        window,
        limit_rules: &state.config.contract.limits,
        end,
        funding_review,
        scope: &scope,
        root: artifact
            .joint_kernel(runtime)
            .state_key(time, &incremental)?,
        prefix_checks: None,
        root_omissions: Default::default(),
        public_forecast_cache: runtime.law.fifo.as_ref().and_then(|params| {
            crate::joint::market::PublicForecastCache::new(params, contract.options.maximum_states)
        }).map(std::sync::Arc::new),
        flat_wait_cache: std::sync::OnceLock::new(),
    };
    policy.prefix_checks = Some(check_root_prefixes(
        &policy,
        state,
        posterior,
        &incremental,
        now_ns,
        request_time,
        observation_only,
    )?);
    match paired_decision(
        &policy,
        state,
        information,
        posterior,
        &incremental,
        now_ns,
        observation_only,
        artifact_hash,
    ) {
        Ok(decision) => Ok(decision),
        Err(reason) => {
            let mut omissions = policy.root_omissions.into_inner().diagnostics;
            omissions.extend(scope.omissions.iter().cloned());
            // Callers classify the refusal by its text: a support or compute
            // refusal is its constant, optionally followed by ": <where>".
            // Appended diagnostics must not turn either into a model fault.
            let classified = qvi::compute_deadline(&reason)
                || qvi::outside_value_support(&reason);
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
