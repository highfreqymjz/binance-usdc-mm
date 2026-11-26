//! Observed account wealth across one fixed-T inventory cycle in the Core WAL.
use super::{Action, Event, Result, State, action_id, controller};
use mm_core::engine::CommandStatus;
use mm_core::joint::{qvi::{ConditionedBellmanBudget, cell_enclosure::Interval}, qvi_runtime::Proposal};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub artifact_sha256: String,
    pub candidate_sha256: String,
    pub exit_policy_sha256: String,
    pub action_id: String,
    pub decision_wal_sequence: u64,
    pub reconciliation_wal_sequence: u64,
    pub decision_ns: u64,
    pub terminal_ns: u64,
    pub reconciliation_ns: u64,
    pub reconciliation_sha256: String,
    pub attempted_root_commands: Vec<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub root_commands: Vec<u64>,
    pub approved_disposal_decisions: u64,
    /// A protective or watchdog exit can finish the same cash cycle.
    pub used_unbound_exit: bool,
    pub money_decimals: u8,
    /// Difference of two floored trading-cash balances, within one atom of
    /// the ledger's exact difference. Capital flows are removed by Ledger.
    pub observed_trading_cash_change_atoms: i128,
    /// Utility of reconciled flat account equity under the original mandate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_account_utility: Option<f64>,
    /// Outward bounds using the exact settled balance including fee residuals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_account_utility_bounds: Option<Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_exposure: Option<InitialExposure>,
    /// Final flat trading wealth minus the marked wealth at the decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_marked_wealth_change_atoms: Option<i128>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frozen_pair: Option<FrozenPair>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenPair {
    pub contract_sha256: String,
    pub proposal_sha256: String,
    pub policy_sha256: String,
    pub baseline: String,
    pub selected: String,
    pub mode: usize,
    pub coordinates: Vec<f64>,
    /// Candidate-minus-reference bounds after transport to the conditioned law.
    pub forecasts: BTreeMap<String, Interval>,
    /// Bounds under the represented posterior, available even when transport
    /// requires a payoff range that has not yet been established.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub represented_forecasts: BTreeMap<String, Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub posterior_budget: Option<ConditionedBellmanBudget>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InitialExposure {
    pub position_atoms: i64,
    pub mark_atoms: i64,
    pub mark_receive_ns: u64,
    pub money_decimals: u8,
    pub marked_trading_wealth_atoms: i128,
    pub open_orders: Vec<u64>,
    pub unresolved_commands: Vec<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnsettledPair {
    pub artifact_sha256: String,
    pub exit_policy_sha256: String,
    pub decision_wal_sequence: u64,
    pub decision_ns: u64,
    pub terminal_ns: u64,
    pub cut_wal_sequence: u64,
    pub attempted_root_commands: Vec<u64>,
    pub frozen_pair: FrozenPair,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_exposure: Option<InitialExposure>,
    pub reason: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Cycle {
    artifact_sha256: String,
    candidate_sha256: String,
    exit_policy_sha256: String,
    action_id: String,
    decision_wal_sequence: u64,
    decision_ns: u64,
    terminal_ns: u64,
    start_cash: i128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    utility: Option<mm_core::joint::wealth::CapitalUtility>,
    initial_exposure: Option<InitialExposure>,
    root_commands: BTreeSet<u64>,
    attempted_root_commands: BTreeSet<u64>,
    approved_disposal_decisions: u64,
    used_unbound_exit: bool,
    frozen_pair: Option<FrozenPair>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub(super) struct Replay {
    active: Option<Cycle>,
    pub(super) outcomes: Vec<Outcome>,
    unsettled: Vec<UnsettledPair>,
}

fn freeze_pair(before: &State, proposal: &Proposal) -> Result<Option<FrozenPair>> {
    let report = &proposal.decision.error_report;
    let (Some(comparison), Some(chosen), Some(action)) = (
        &report.root_comparison,
        &report.chosen_candidate,
        action_id(&proposal.decision.choice),
    ) else {
        return Ok(None);
    };
    let terminal = before.continuous.as_ref()
        .ok_or("paired evidence lacks its continuous artifact")?
        .decision_window_end(proposal.decision.time)?;
    let Some(selected) = comparison.candidates.iter().find(|row| {
        row.action == *chosen
            && row.action == action
            && row.plan == proposal.plan
            && (proposal.decision.time + row.review_seconds).min(terminal)
                == proposal.decision.next_review
            && row.prefix_risk_refusal.is_none()
    }) else {
        return Ok(None);
    };
    if !comparison.candidates.iter().any(|row| {
        row.action == comparison.baseline && row.prefix_risk_refusal.is_none()
    }) {
        return Ok(None);
    }
    let mut forecasts = BTreeMap::new();
    let mut represented_forecasts = BTreeMap::new();
    for row in &comparison.candidates {
        if row.prefix_risk_refusal.is_some() {
            continue;
        }
        if let Some(delta) = row.represented_delta {
            delta.validate()?;
            represented_forecasts.insert(row.action.clone(), delta);
        }
        if let Some(delta) = row.numerical_delta {
            delta.validate()?;
            forecasts.insert(row.action.clone(), delta);
        }
    }
    let actions: BTreeSet<_> = forecasts.keys().chain(represented_forecasts.keys()).collect();
    if !actions.contains(&selected.action) || !actions.contains(&comparison.baseline) || actions.len() < 2 {
        return Ok(None);
    }
    Ok(Some(FrozenPair {
        contract_sha256: controller::fingerprint(&before.config.contract)?,
        proposal_sha256: controller::fingerprint(proposal)?,
        policy_sha256: comparison.policy_sha256.clone(),
        baseline: comparison.baseline.clone(),
        selected: selected.action.clone(),
        mode: proposal.decision.state.mode,
        coordinates: proposal.decision.state.coordinates.clone(),
        forecasts,
        represented_forecasts,
        posterior_budget: comparison.posterior_budget,
    }))
}

fn command_settled(status: CommandStatus) -> bool {
    matches!(status, CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned)
}

fn flat_and_settled(state: &State) -> bool {
    state.position_confirmed
        && state.ledger.position == 0
        && state.ledger.missing_fees() == 0
        && state.orders.values().all(|order| order.order.terminal)
        && state.commands.values().all(|intent| command_settled(intent.status))
        && state.venue_sweep.open_algo_orders == Some(0)
}

impl Replay {
    fn censor(&mut self, sequence: u64, reason: &str, refused: &mut BTreeMap<String, u64>) {
        let Some(cycle) = self.active.take() else { return };
        super::count(refused, reason);
        if let Some(frozen_pair) = cycle.frozen_pair {
            self.unsettled.push(UnsettledPair {
                artifact_sha256: cycle.artifact_sha256,
                exit_policy_sha256: cycle.exit_policy_sha256,
                decision_wal_sequence: cycle.decision_wal_sequence,
                decision_ns: cycle.decision_ns,
                terminal_ns: cycle.terminal_ns,
                cut_wal_sequence: sequence,
                attempted_root_commands: cycle.attempted_root_commands.into_iter().collect(),
                frozen_pair,
                initial_exposure: cycle.initial_exposure,
                reason: reason.to_owned(),
            });
        }
    }

    pub(super) fn advance(
        &mut self,
        sequence: u64,
        before: &State,
        event: &Event,
        after: &State,
        live_bound: bool,
        refused: &mut BTreeMap<String, u64>,
    ) -> Result<()> {
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            self.censor(sequence, "settled_cycle_crosses_clock_discontinuity", refused);
            return Ok(());
        }
        if let Some(cycle) = self.active.as_mut() {
            let other_risk = match event {
                Event::ContinuousDecision { proposal, .. } => proposal
                    .plan
                    .commands
                    .iter()
                    .any(|c| matches!(c.action, Action::Post { .. } | Action::Amend { .. })),
                Event::Attempt { command_id, .. } => {
                    !cycle.root_commands.contains(command_id)
                        && after.commands.get(command_id).is_some_and(|intent| {
                            matches!(
                                intent.command.action,
                                Action::Post { .. } | Action::Amend { .. }
                            )
                        })
                }
                _ => false,
            };
            let release_changed = !match (&before.continuous, &after.continuous) {
                (Some(prior), Some(current)) => {
                    std::sync::Arc::ptr_eq(prior, current)
                        || prior.identity()?.0 == current.identity()?.0
                }
                _ => false,
            };
            if other_risk || release_changed {
                self.censor(sequence, "settled_cycle_policy_changed", refused);
                // The new decision may open a different episode from a flat
                // account. The interrupted episode retains its censor boundary.
                return self.start(sequence, before, event, live_bound);
            }
            match event {
                Event::Attempt { command_id, .. } if cycle.root_commands.contains(command_id) => {
                    cycle.attempted_root_commands.insert(*command_id);
                }
                Event::SafeExit { exit, .. } => {
                    if exit
                        .disposal
                        .as_ref()
                        .is_some_and(|binding| binding.policy_hash == cycle.exit_policy_sha256)
                    {
                        cycle.approved_disposal_decisions = cycle
                            .approved_disposal_decisions
                            .checked_add(1)
                            .ok_or("settled cycle disposal count overflow")?;
                    } else {
                        cycle.used_unbound_exit = true;
                    }
                }
                Event::Prepare { .. } | Event::ProtectiveCancelRequested { .. } => {
                    cycle.used_unbound_exit = true;
                }
                _ => {}
            }
            if let Event::Reconciliation(snapshot) = event
                && live_bound
                && snapshot.started_ns >= cycle.terminal_ns
                && snapshot.position == 0
                && snapshot.orders.iter().all(|order| order.terminal)
                && after
                    .recovery
                    .as_ref()
                    .is_some_and(|report| report.issues.is_empty())
                && after.venue_sweep.algo_checked_ns.is_some_and(|time| {
                    snapshot.started_ns <= time && time <= snapshot.completed_ns
                })
                && flat_and_settled(after)
            {
                let cash = after.ledger.trading_cash(snapshot.money_decimals)?;
                let change = cash
                    .checked_sub(cycle.start_cash)
                    .ok_or("settled cycle cash overflow")?;
                let marked_change = cycle.initial_exposure.as_ref().map(|initial| {
                    if initial.money_decimals != snapshot.money_decimals {
                        return Err("settled cycle changed money units".to_string());
                    }
                    cash.checked_sub(initial.marked_trading_wealth_atoms)
                        .ok_or_else(|| "settled cycle marked wealth overflow".to_string())
                }).transpose()?;
                let utility = cycle.utility.as_ref()
                    .filter(|utility| after.config.mandate.utility.eq(*utility));
                let (terminal_account_utility, terminal_account_utility_bounds) = if let Some(utility) = utility {
                    let (cash, denominator) = after.ledger.exact_cash_ratio(snapshot.money_decimals)?;
                    // Keep the cash outcome when a loss tail exceeds numeric support.
                    (utility.terminal(cash.div_euclid(denominator)).ok(),
                     utility.settled_bounds(cash, denominator).ok())
                } else {
                    (None, None)
                };
                let cycle = self.active.take().expect("active cycle");
                self.outcomes.push(Outcome {
                    artifact_sha256: cycle.artifact_sha256,
                    candidate_sha256: cycle.candidate_sha256,
                    exit_policy_sha256: cycle.exit_policy_sha256,
                    action_id: cycle.action_id,
                    decision_wal_sequence: cycle.decision_wal_sequence,
                    reconciliation_wal_sequence: sequence,
                    decision_ns: cycle.decision_ns,
                    terminal_ns: cycle.terminal_ns,
                    reconciliation_ns: snapshot.completed_ns,
                    reconciliation_sha256: controller::fingerprint(snapshot)?,
                    attempted_root_commands: cycle.attempted_root_commands.into_iter().collect(),
                    root_commands: cycle.root_commands.into_iter().collect(),
                    approved_disposal_decisions: cycle.approved_disposal_decisions,
                    used_unbound_exit: cycle.used_unbound_exit,
                    money_decimals: snapshot.money_decimals,
                    observed_trading_cash_change_atoms: change,
                    terminal_account_utility,
                    terminal_account_utility_bounds,
                    initial_exposure: cycle.initial_exposure,
                    observed_marked_wealth_change_atoms: marked_change,
                    frozen_pair: cycle.frozen_pair,
                });
            }
            return Ok(());
        }

        self.start(sequence, before, event, live_bound)
    }

    fn start(&mut self, sequence: u64, before: &State, event: &Event, live_bound: bool) -> Result<()> {
        let Event::ContinuousDecision { proposal, .. } = event else {
            return Ok(());
        };
        let Some(artifact) = &before.continuous else {
            return Ok(());
        };
        if !live_bound
            || !before.position_confirmed
            || before.ledger.missing_fees() != 0
            || before.venue_sweep.open_algo_orders != Some(0)
            || !before
                .recovery
                .as_ref()
                .is_some_and(|report| report.issues.is_empty())
            || !before.health.as_ref().is_some_and(|health| {
                health.reconciled_position == before.ledger.position
                    && health.observed_ns <= proposal.now_ns
                    && proposal.now_ns < health.valid_until_ns.min(health.private_valid_until_ns)
                    && before
                        .venue_sweep
                        .algo_checked_ns
                        .is_some_and(|time| health.observed_ns <= time && time <= proposal.now_ns)
            })
            || artifact.expires_ns != proposal.expires_ns
            || proposal.now_ns >= artifact.expires_ns
        {
            return Ok(());
        }
        let Some(id) = action_id(&proposal.decision.choice) else {
            return Ok(());
        };
        let Ok(policy) = artifact.approved_exit_policy_identity() else {
            return Ok(());
        };
        if before.config.mandate.exit_policy.as_deref() != Some(policy.as_str()) {
            return Ok(());
        }
        let frozen_pair = freeze_pair(before, proposal)?;
        let initial_exposure = if flat_and_settled(before) {
            if frozen_pair.is_none() && !proposal.plan.commands.iter().any(|command| {
                matches!(command.action, Action::Post { .. } | Action::Amend { .. })
            }) {
                return Ok(());
            }
            None
        } else {
            let Some(health) = before.health.as_ref() else { return Ok(()) };
            let Some(maximum_age_ns) = before.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000) else {
                return Err("settled cycle mark age overflow".into());
            };
            let mark = before.official_mark.as_ref()
                .filter(|mark| mark.receive_ns > health.observed_ns)
                .map_or((health.mark_price, health.observed_ns), |mark| (mark.price_atoms, mark.receive_ns));
            if frozen_pair.is_none() || mark.0 <= 0 || mark.1 > proposal.now_ns
                || proposal.now_ns - mark.1 > maximum_age_ns
            {
                return Ok(());
            }
            let money_decimals = before.config.contract.money_decimals;
            Some(InitialExposure {
                position_atoms: before.ledger.position,
                mark_atoms: mark.0,
                mark_receive_ns: mark.1,
                money_decimals,
                marked_trading_wealth_atoms: before.ledger.trading_wealth(mark.0, money_decimals)?,
                open_orders: before.orders.iter()
                    .filter_map(|(&id, order)| (!order.order.terminal).then_some(id)).collect(),
                unresolved_commands: before.commands.iter()
                    .filter_map(|(&id, intent)| (!command_settled(intent.status)).then_some(id)).collect(),
            })
        };
        self.active = Some(Cycle {
            artifact_sha256: proposal.artifact_hash.clone(),
            candidate_sha256: proposal.readiness.candidate_hash.clone(),
            exit_policy_sha256: policy,
            action_id: id.to_owned(),
            decision_wal_sequence: sequence,
            decision_ns: proposal.now_ns,
            terminal_ns: artifact.expires_ns,
            utility: Some(before.config.mandate.utility.clone()),
            start_cash: before.ledger.trading_cash(before.config.contract.money_decimals)?,
            initial_exposure,
            root_commands: proposal.plan.commands.iter().map(|c| c.id).collect(),
            attempted_root_commands: BTreeSet::new(),
            approved_disposal_decisions: 0,
            used_unbound_exit: false,
            frozen_pair,
        });
        Ok(())
    }

    pub(super) fn finish(
        mut self,
        cut: u64,
        refused: &mut BTreeMap<String, u64>,
    ) -> (Vec<Outcome>, Vec<UnsettledPair>) {
        self.censor(cut, "settled_cycle_missing_final_reconciliation", refused);
        (self.outcomes, self.unsettled)
    }
}
