//! Offline extraction and scoring of real own-order evidence from the Core WAL.
//! Public recordings cannot produce this dataset: decisions, durable command
//! attempts, authoritative receipts, fills, fees and mature official marks must
//! all be present in one causally replayable Core history.
use crate::Result;
use mm_core::{
    engine::{Engine, Event, State},
    joint::{control::Action, controller, qvi::Choice, qvi_runtime::ActionQualification},
    journal::TailPolicy,
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::Path,
};

pub const FORMAT: &str = "mm-action-evidence-v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Censoring {
    Filled,
    Closed,
    ActiveAtMaturity,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub source_artifact_sha256: String,
    pub contract_sha256: String,
    pub mode: usize,
    pub action_id: String,
    pub template_sha256: String,
    pub candidate_sha256: String,
    pub proposal_sequence: u64,
    pub decision_ns: u64,
    pub expires_ns: u64,
    pub command_ids: Vec<u64>,
    pub order_ids: Vec<u64>,
    pub prepare_ns: Option<u64>,
    pub first_attempt_ns: Option<u64>,
    pub last_receipt_ns: Option<u64>,
    pub notification_latency_ns: Option<u64>,
    pub filled_quantity: i64,
    pub partial_fill: bool,
    pub cancel_pending: bool,
    pub unknown_interval: bool,
    pub fee_atoms: i128,
    pub mature_ns: u64,
    pub mature_mark_atoms: i64,
    pub net_wealth_atoms: i128,
    pub censoring: Censoring,
    /// False records are retained for audit but never enter a fit or a
    /// qualification. The reason is in Dataset::refused.
    pub identified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dataset {
    pub format: String,
    pub wal_path: String,
    pub wal_sha256: String,
    pub maturity_ns: u64,
    pub observations: Vec<Observation>,
    pub refused: BTreeMap<String, u64>,
    pub last_sequence: u64,
    pub last_clock_ns: u64,
    pub caveats: Vec<String>,
}

#[derive(Debug, Clone)]
struct Episode {
    source_artifact_sha256: String,
    contract_sha256: String,
    mode: usize,
    action_id: String,
    template_sha256: String,
    candidate_sha256: String,
    proposal_sequence: u64,
    decision_ns: u64,
    expires_ns: u64,
    command_ids: Vec<u64>,
    order_ids: Vec<u64>,
    prepare_ns: Option<u64>,
    attempts: BTreeMap<u64, u64>,
    receipts: BTreeMap<u64, u64>,
    resolved: BTreeSet<u64>,
    accepted: bool,
    rejected: bool,
    filled_quantity: i64,
    partial_fill: bool,
    cancel_pending: bool,
    unknown_interval: bool,
    fee_atoms: i128,
    unknown_fee: bool,
    initial_wealth_atoms: i128,
}

fn count(map: &mut BTreeMap<String, u64>, reason: &str) {
    *map.entry(reason.to_owned()).or_default() += 1;
}

fn file_sha256(path: &Path) -> Result<String> {
    let mut file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

fn action_id(choice: &Choice) -> Option<&str> {
    match choice {
        Choice::Wait(id) | Choice::Intervene(id) => Some(id),
        Choice::Boundary | Choice::Terminal => None,
    }
}

fn command_order(action: &Action) -> Option<u64> {
    match action {
        Action::Post { key, .. } | Action::Amend { key, .. } | Action::Cancel { key } => {
            Some(key.id)
        }
        Action::Reduce { .. } => None,
    }
}

fn observe_pending(episode: &mut Episode, state: &State) {
    for id in &episode.order_ids {
        let Some(order) = state.orders.get(id) else {
            continue;
        };
        match order.order.pending {
            Pending::Cancel | Pending::Amend { .. } => episode.cancel_pending = true,
            Pending::UnknownPlace | Pending::UnknownCancel | Pending::UnknownAmend { .. } => {
                episode.unknown_interval = true
            }
            Pending::None | Pending::Place => {}
        }
    }
}

/// Extract real own-order observations without opening the WAL for writing.
pub fn export(
    wal: &Path,
    maximum_record_bytes: usize,
    policy: TailPolicy,
    maturity_ns: u64,
) -> Result<Dataset> {
    if maturity_ns == 0 {
        return Err("action evidence maturity must be positive".into());
    }
    let mut episodes: BTreeMap<u64, Episode> = BTreeMap::new();
    let mut command_episode: BTreeMap<u64, u64> = BTreeMap::new();
    let mut order_episodes: BTreeMap<u64, BTreeSet<u64>> = BTreeMap::new();
    let mut observations = Vec::new();
    let mut refused = BTreeMap::new();
    let final_state = Engine::inspect_history(
        wal,
        maximum_record_bytes,
        policy,
        |sequence, before, event, after| {
            if let Event::ContinuousDecision { proposal, .. } = event {
                let Some(id) = action_id(&proposal.decision.choice) else {
                    return Ok(());
                };
                let Some(artifact) = before.continuous.as_ref() else {
                    count(&mut refused, "decision_without_installed_artifact");
                    return Ok(());
                };
                if proposal.artifact_hash != artifact.identity()?.0 {
                    return Err("decision artifact identity disagrees with Core state".into());
                }
                if !artifact.adds_risk_offline(proposal.decision.state.mode, id)? {
                    return Ok(());
                }
                let template = artifact
                    .execution
                    .as_ref()
                    .and_then(|execution| {
                        execution.templates.iter().find(|template| {
                            template.mode == proposal.decision.state.mode
                                && template.action_id == id
                        })
                    })
                    .ok_or("risk decision lacks released execution template")?;
                let mark = before
                    .official_mark
                    .as_ref()
                    .ok_or("risk decision lacks official mark")?;
                if mark.receive_ns > proposal.now_ns {
                    return Err("decision precedes its official mark".into());
                }
                let command_ids: Vec<_> = proposal.plan.commands.iter().map(|c| c.id).collect();
                if command_ids.is_empty() {
                    return Err("risk decision has no executable commands".into());
                }
                let order_ids: BTreeSet<_> = proposal
                    .plan
                    .commands
                    .iter()
                    .filter_map(|command| command_order(&command.action))
                    .collect();
                let episode_id = sequence;
                for command_id in &command_ids {
                    if command_episode.insert(*command_id, episode_id).is_some() {
                        return Err("command identity reused across decisions".into());
                    }
                }
                for order_id in &order_ids {
                    order_episodes
                        .entry(*order_id)
                        .or_default()
                        .insert(episode_id);
                }
                episodes.insert(
                    episode_id,
                    Episode {
                        source_artifact_sha256: proposal.artifact_hash.clone(),
                        contract_sha256: controller::fingerprint(&before.config.contract)?,
                        mode: proposal.decision.state.mode,
                        action_id: id.to_owned(),
                        template_sha256: controller::fingerprint(template)?,
                        candidate_sha256: proposal.readiness.candidate_hash.clone(),
                        proposal_sequence: sequence,
                        decision_ns: proposal.now_ns,
                        expires_ns: proposal.expires_ns,
                        command_ids,
                        order_ids: order_ids.into_iter().collect(),
                        prepare_ns: None,
                        attempts: BTreeMap::new(),
                        receipts: BTreeMap::new(),
                        resolved: BTreeSet::new(),
                        accepted: false,
                        rejected: false,
                        filled_quantity: 0,
                        partial_fill: false,
                        cancel_pending: false,
                        unknown_interval: false,
                        fee_atoms: 0,
                        unknown_fee: false,
                        initial_wealth_atoms: before.ledger.trading_wealth(
                            mark.price_atoms,
                            before.config.contract.money_decimals,
                        )?,
                    },
                );
            }

            match event {
                Event::Prepare { plan, now_ns, .. } => {
                    for command in &plan.commands {
                        if let Some(episode) = command_episode
                            .get(&command.id)
                            .and_then(|id| episodes.get_mut(id))
                        {
                            episode.prepare_ns =
                                Some(episode.prepare_ns.map_or(*now_ns, |v| v.min(*now_ns)));
                        }
                    }
                }
                Event::Attempt {
                    command_id, now_ns, ..
                } => {
                    if let Some(episode) = command_episode
                        .get(command_id)
                        .and_then(|id| episodes.get_mut(id))
                    {
                        episode.attempts.insert(*command_id, *now_ns);
                    }
                }
                Event::Timeout { command_id } => {
                    if let Some(episode) = command_episode
                        .get(command_id)
                        .and_then(|id| episodes.get_mut(id))
                    {
                        episode.unknown_interval = true;
                        episode.resolved.insert(*command_id);
                    }
                }
                Event::Receipt(receipt) => {
                    if let Some(episode) = command_episode
                        .get(&receipt.command_id)
                        .and_then(|id| episodes.get_mut(id))
                    {
                        episode.receipts.insert(receipt.command_id, after.clock_ns);
                        episode.resolved.insert(receipt.command_id);
                        episode.accepted |= receipt.accepted;
                        episode.rejected |= !receipt.accepted;
                    }
                }
                Event::Fill { order_id, trade } => {
                    if let Some(ids) = order_episodes.get(order_id) {
                        for id in ids {
                            if let Some(episode) = episodes.get_mut(id) {
                                episode.filled_quantity = episode
                                    .filled_quantity
                                    .checked_add(trade.quantity)
                                    .ok_or("evidence fill quantity overflow")?;
                                if let Some(fee) = trade.fee {
                                    episode.fee_atoms = episode
                                        .fee_atoms
                                        .checked_add(fee)
                                        .ok_or("evidence fee overflow")?;
                                } else {
                                    episode.unknown_fee = true;
                                }
                                episode.partial_fill |=
                                    after.orders.get(order_id).is_some_and(|order| {
                                        order.order.filled > 0 && !order.order.terminal
                                    });
                            }
                        }
                    }
                }
                _ => {}
            }
            for episode in episodes.values_mut() {
                observe_pending(episode, after);
            }

            if let Event::OfficialMark(mark) = event {
                let due: Vec<_> = episodes
                    .iter()
                    .filter_map(|(id, episode)| {
                        episode
                            .decision_ns
                            .checked_add(maturity_ns)
                            .is_some_and(|mature| mark.receive_ns >= mature)
                            .then_some(*id)
                    })
                    .collect();
                for id in due {
                    let episode = episodes.remove(&id).expect("due episode exists");
                    for command in &episode.command_ids {
                        command_episode.remove(command);
                    }
                    for order in &episode.order_ids {
                        if let Some(ids) = order_episodes.get_mut(order) {
                            ids.remove(&id);
                            if ids.is_empty() {
                                order_episodes.remove(order);
                            }
                        }
                    }
                    let commands_resolved = episode
                        .command_ids
                        .iter()
                        .all(|command| episode.resolved.contains(command));
                    let identified = commands_resolved
                        && !episode.unknown_interval
                        && !episode.unknown_fee
                        && episode.attempts.len() == episode.command_ids.len();
                    if !commands_resolved {
                        count(&mut refused, "unresolved_command_at_maturity");
                    }
                    if episode.unknown_interval {
                        count(&mut refused, "unknown_execution_interval");
                    }
                    if episode.unknown_fee {
                        count(&mut refused, "fill_fee_unknown");
                    }
                    if episode.attempts.len() != episode.command_ids.len() {
                        count(&mut refused, "command_not_durably_attempted");
                    }
                    let active = episode.order_ids.iter().any(|order_id| {
                        after
                            .orders
                            .get(order_id)
                            .is_some_and(|order| !order.order.terminal)
                    });
                    let censoring = if episode.filled_quantity > 0 && !active {
                        Censoring::Filled
                    } else if active {
                        Censoring::ActiveAtMaturity
                    } else if episode.rejected && !episode.accepted {
                        Censoring::Rejected
                    } else {
                        Censoring::Closed
                    };
                    let first_attempt_ns = episode.attempts.values().copied().min();
                    let last_receipt_ns = episode.receipts.values().copied().max();
                    let notification_latency_ns = match (first_attempt_ns, last_receipt_ns) {
                        (Some(start), Some(end)) => end.checked_sub(start),
                        _ => None,
                    };
                    observations.push(Observation {
                        source_artifact_sha256: episode.source_artifact_sha256,
                        contract_sha256: episode.contract_sha256,
                        mode: episode.mode,
                        action_id: episode.action_id,
                        template_sha256: episode.template_sha256,
                        candidate_sha256: episode.candidate_sha256,
                        proposal_sequence: episode.proposal_sequence,
                        decision_ns: episode.decision_ns,
                        expires_ns: episode.expires_ns,
                        command_ids: episode.command_ids,
                        order_ids: episode.order_ids,
                        prepare_ns: episode.prepare_ns,
                        first_attempt_ns,
                        last_receipt_ns,
                        notification_latency_ns,
                        filled_quantity: episode.filled_quantity,
                        partial_fill: episode.partial_fill,
                        cancel_pending: episode.cancel_pending,
                        unknown_interval: episode.unknown_interval,
                        fee_atoms: episode.fee_atoms,
                        mature_ns: mark.receive_ns,
                        mature_mark_atoms: mark.price_atoms,
                        net_wealth_atoms: after
                            .ledger
                            .trading_wealth(mark.price_atoms, after.config.contract.money_decimals)?
                            .checked_sub(episode.initial_wealth_atoms)
                            .ok_or("evidence wealth overflow")?,
                        censoring,
                        identified,
                    });
                }
            }
            Ok(())
        },
    )?;
    if !episodes.is_empty() {
        count(&mut refused, "missing_mature_official_mark");
    }
    observations.sort_by_key(|observation| observation.decision_ns);
    Ok(Dataset {
        format: FORMAT.into(),
        wal_path: wal.display().to_string(),
        wal_sha256: file_sha256(wal)?,
        maturity_ns,
        observations,
        refused,
        last_sequence: final_state.sequence,
        last_clock_ns: final_state.clock_ns,
        caveats: vec![
            "qualification evidence is real Core WAL history; it is not public queue inference, synthetic fill, replayed execution or simulated PnL".into(),
            "active orders at maturity are right-censored; UNKNOWN execution intervals and unknown fees are retained for audit but excluded from qualification".into(),
        ],
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualificationPlan {
    pub minimum_train_samples: u64,
    pub minimum_holdout_samples: u64,
    pub maximum_tail_loss_atoms: i128,
    pub valid_from_ns: u64,
    pub valid_until_ns: u64,
    pub maximum_evidence_age_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Score {
    pub qualification: Option<ActionQualification>,
    pub source_artifact_sha256: String,
    pub mode: usize,
    pub action_id: String,
    pub template_sha256: String,
    pub train_samples: u64,
    pub holdout_samples: u64,
    pub train_fill_probability: f64,
    pub holdout_log_likelihood: f64,
    pub baseline_log_likelihood: f64,
    pub worst_holdout_loss_atoms: i128,
    pub refusal: Option<String>,
}

fn component_hash<T: Serialize>(
    name: &str,
    rows: &[&Observation],
    project: impl Fn(&Observation) -> T,
) -> Result<String> {
    controller::fingerprint(&(
        name,
        rows.iter().map(|row| project(row)).collect::<Vec<_>>(),
    ))
}

/// Chronological train/holdout scoring. A qualification is emitted only when
/// the same source artifact and exact execution template have enough identified
/// real observations, beat the declared neutral baseline out of sample, and
/// respect the conservative held-out tail-loss bound.
pub fn score(
    dataset: &Dataset,
    holdout_fraction: f64,
    plan: &QualificationPlan,
) -> Result<Vec<Score>> {
    if dataset.format != FORMAT
        || !(0.0 < holdout_fraction && holdout_fraction < 1.0)
        || plan.minimum_train_samples == 0
        || plan.minimum_holdout_samples == 0
        || plan.maximum_tail_loss_atoms < 0
        || plan.valid_from_ns >= plan.valid_until_ns
        || plan.maximum_evidence_age_ns == 0
    {
        return Err("invalid action qualification scoring contract".into());
    }
    let mut groups: BTreeMap<(String, usize, String, String), Vec<&Observation>> = BTreeMap::new();
    for observation in dataset.observations.iter().filter(|row| row.identified) {
        groups
            .entry((
                observation.source_artifact_sha256.clone(),
                observation.mode,
                observation.action_id.clone(),
                observation.template_sha256.clone(),
            ))
            .or_default()
            .push(observation);
    }
    let mut scores = Vec::new();
    for ((source_artifact, mode, action_id, template_sha256), mut rows) in groups {
        rows.sort_by_key(|row| row.decision_ns);
        let split = ((rows.len() as f64) * (1.0 - holdout_fraction)).floor() as usize;
        let split = split.clamp(1, rows.len().saturating_sub(1));
        let (train, holdout) = rows.split_at(split);
        let train_fills = train.iter().filter(|row| row.filled_quantity > 0).count() as f64;
        let probability = (train_fills + 0.5) / (train.len() as f64 + 1.0);
        let log_likelihood = holdout.iter().fold(0.0, |sum, row| {
            sum + if row.filled_quantity > 0 {
                probability.ln()
            } else {
                (1.0 - probability).ln()
            }
        });
        let baseline = (holdout.len() as f64) * 0.5f64.ln();
        let worst_loss = holdout
            .iter()
            .map(|row| row.net_wealth_atoms.saturating_neg().max(0))
            .max()
            .unwrap_or(0);
        let freshest = rows.iter().map(|row| row.mature_ns).max().unwrap_or(0);
        let stale = freshest > plan.valid_from_ns
            || plan.valid_from_ns.saturating_sub(freshest) > plan.maximum_evidence_age_ns;
        let holdout_fills = holdout.iter().filter(|row| row.filled_quantity > 0).count();
        let refusal = if train.len() < plan.minimum_train_samples as usize {
            Some("insufficient identified training observations".to_string())
        } else if holdout.len() < plan.minimum_holdout_samples as usize {
            Some("insufficient identified held-out observations".to_string())
        } else if train_fills == 0.0 {
            Some("no identified training fill; fill probability not identified".to_string())
        } else if holdout_fills == 0 {
            Some("no identified held-out fill; qualification not identified".to_string())
        } else if stale {
            Some("own-order evidence is not fresh at qualification start".to_string())
        } else if log_likelihood < baseline {
            Some("held-out fill likelihood does not beat neutral baseline".to_string())
        } else if worst_loss > plan.maximum_tail_loss_atoms {
            Some("held-out tail loss exceeds qualification bound".to_string())
        } else {
            None
        };
        let qualification = if refusal.is_none() {
            let report_sha256 = controller::fingerprint(&(
                FORMAT,
                &dataset.wal_sha256,
                &source_artifact,
                mode,
                &action_id,
                &template_sha256,
                train
                    .iter()
                    .map(|row| row.proposal_sequence)
                    .collect::<Vec<_>>(),
                holdout
                    .iter()
                    .map(|row| row.proposal_sequence)
                    .collect::<Vec<_>>(),
                probability,
                log_likelihood,
                baseline,
                worst_loss,
                plan,
            ))?;
            Some(ActionQualification {
                mode,
                action_id: action_id.clone(),
                template_sha256: template_sha256.clone(),
                source_artifact_sha256: source_artifact.clone(),
                evidence_report_sha256: report_sha256,
                survival_censoring_sha256: component_hash("survival_censoring", &rows, |row| {
                    (row.censoring.clone(), row.decision_ns, row.mature_ns)
                })?,
                partial_fill_sha256: component_hash("partial_fill", &rows, |row| {
                    (row.filled_quantity, row.partial_fill)
                })?,
                cancel_pending_sha256: component_hash("cancel_pending", &rows, |row| {
                    (row.cancel_pending, row.unknown_interval)
                })?,
                notification_latency_sha256: component_hash(
                    "notification_latency",
                    &rows,
                    |row| row.notification_latency_ns,
                )?,
                mature_price_sha256: component_hash("mature_price", &rows, |row| {
                    (row.mature_ns, row.mature_mark_atoms)
                })?,
                net_wealth_sha256: component_hash("net_wealth", &rows, |row| {
                    (row.net_wealth_atoms, row.fee_atoms)
                })?,
                train_samples: train.len() as u64,
                holdout_samples: holdout.len() as u64,
                holdout_fills: holdout.iter().filter(|row| row.filled_quantity > 0).count() as u64,
                holdout_censored: holdout
                    .iter()
                    .filter(|row| row.censoring == Censoring::ActiveAtMaturity)
                    .count() as u64,
                holdout_improvement_microlog: ((log_likelihood - baseline) * 1_000_000.0).floor()
                    as i64,
                worst_holdout_loss_atoms: worst_loss,
                tail_loss_bound_atoms: plan.maximum_tail_loss_atoms,
                valid_from_ns: plan.valid_from_ns,
                valid_until_ns: plan.valid_until_ns,
            })
        } else {
            None
        };
        scores.push(Score {
            qualification,
            source_artifact_sha256: source_artifact,
            mode,
            action_id,
            template_sha256,
            train_samples: train.len() as u64,
            holdout_samples: holdout.len() as u64,
            train_fill_probability: probability,
            holdout_log_likelihood: log_likelihood,
            baseline_log_likelihood: baseline,
            worst_holdout_loss_atoms: worst_loss,
            refusal,
        });
    }
    Ok(scores)
}
