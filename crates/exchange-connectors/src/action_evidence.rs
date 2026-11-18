//! Offline extraction and scoring of real own-order evidence from the Core WAL.
//! Public recordings cannot produce this dataset: decisions, durable command
//! attempts, authoritative receipts, fills, fees and mature official marks must
//! all be present in one causally replayable Core history.
use crate::Result;
use mm_core::{
    engine::{Engine, Event, Receipt, ReceiptOutcome, State},
    input::Fact,
    joint::{control::Action, controller, qvi::Choice, qvi_runtime::ActionEvidenceSummary},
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

pub const FORMAT: &str = "mm-action-evidence-v5";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Censoring {
    Filled,
    Closed,
    ActiveAtMaturity,
    Rejected,
    AmendCancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    Accepted,
    Rejected,
    AmendCancelled,
}

impl From<ReceiptOutcome> for CommandOutcome {
    fn from(value: ReceiptOutcome) -> Self {
        match value {
            ReceiptOutcome::Accepted => Self::Accepted,
            ReceiptOutcome::Rejected => Self::Rejected,
            ReceiptOutcome::AmendCancelled => Self::AmendCancelled,
        }
    }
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
    /// Exact causal state, action, account, resource and fixed T/g identity.
    /// No interpolation or extrapolation to another state is licensed.
    pub support_sha256: String,
    pub decision_state_sha256: String,
    pub frozen_proposal_sha256: String,
    /// Installed joint law and complete posterior from the committed state
    /// immediately BEFORE this decision. The selected action is in the frozen
    /// proposal; this prior is not a forecast of unobserved counterfactual fills.
    #[serde(deserialize_with = "present_predictor")]
    pub pre_action_predictor: Option<mm_core::learning::FrozenPredictor>,
    /// Recomputed from the committed selected-action state, before outcomes.
    /// An unavailable computation is explicit and cannot qualify the action.
    pub selected_action_forecast: ActionForecast,
    pub proposal_sequence: u64,
    pub decision_ns: u64,
    pub expires_ns: u64,
    pub command_ids: Vec<u64>,
    pub command_outcomes: Vec<(u64, CommandOutcome)>,
    pub order_ids: Vec<u64>,
    pub prepare_ns: Option<u64>,
    pub first_attempt_ns: Option<u64>,
    pub last_receipt_ns: Option<u64>,
    pub notification_latency_ns: Option<u64>,
    pub commands_resolved: bool,
    pub attempted_commands: u64,
    pub filled_quantity: i64,
    pub fills: Vec<FillEvidence>,
    pub partial_fill: bool,
    pub cancel_pending: bool,
    pub unknown_interval: bool,
    pub fee_atoms: i128,
    pub fee_residual: i128,
    pub missing_fee_fills: u64,
    pub mature_ns: u64,
    pub mature_mark_atoms: i64,
    /// Actual account marked-wealth change; None if either endpoint has
    /// unknown fees. This is not terminal liquidatable wealth or causal PnL.
    pub net_wealth_atoms: Option<i128>,
    pub censoring: Censoring,
    /// Legacy all-component completeness summary. Component diagnostics use
    /// their own observation requirements; this flag is never qualification.
    pub identified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ActionForecast {
    Available(mm_core::learning::SelectedActionForecast),
    Unavailable { reason: String },
}

// A missing v5 predictor field is a schema error; explicit null means the
// installed prior was unavailable. Old evidence is never silently upgraded.
fn present_predictor<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<mm_core::learning::FrozenPredictor>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<mm_core::learning::FrozenPredictor>::deserialize(deserializer)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillEvidence {
    pub trade: mm_core::ledger::Trade,
    /// None for a legacy standalone Fill: a Core clock is not a receive time.
    pub receive_ns: Option<u64>,
    pub source: Option<String>,
    pub evidence_hash: Option<String>,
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
    support_sha256: String,
    decision_state_sha256: String,
    frozen_proposal_sha256: String,
    pre_action_predictor: Option<mm_core::learning::FrozenPredictor>,
    selected_action_forecast: ActionForecast,
    proposal_sequence: u64,
    decision_ns: u64,
    expires_ns: u64,
    command_ids: Vec<u64>,
    order_ids: Vec<u64>,
    prepare_ns: Option<u64>,
    attempts: BTreeMap<u64, u64>,
    receipts: BTreeMap<u64, u64>,
    receipt_candidates: BTreeMap<u64, (Receipt, Option<u64>)>,
    outcomes: BTreeMap<u64, CommandOutcome>,
    resolved: BTreeSet<u64>,
    accepted: bool,
    rejected: bool,
    filled_quantity: i64,
    fills: BTreeMap<u64, FillEvidence>,
    partial_fill: bool,
    cancel_pending: bool,
    unknown_interval: bool,

    initial_wealth_atoms: Option<i128>,
}

/// Apply a canonical ledger change. A fee completion belongs to the original
/// Fill, retaining that Fill's first receive/source identity and quantity.
fn record_fill(
    fills: &mut BTreeMap<u64, FillEvidence>,
    quantity: &mut i64,
    confirmed: &mm_core::ledger::Trade,
    first_ledger_observation: bool,
    provenance: Option<(u64, &str, &str)>,
) -> Result<bool> {
    if let Some(existing) = fills.get_mut(&confirmed.id) {
        if existing.trade.symbol != confirmed.symbol
            || existing.trade.side != confirmed.side
            || existing.trade.quantity != confirmed.quantity
            || existing.trade.price != confirmed.price
        {
            return Err("Fill identity changed its economic payload".into());
        }
        existing.trade = confirmed.clone();
        return Ok(false);
    }
    if !first_ledger_observation {
        return Ok(false);
    }
    *quantity = quantity
        .checked_add(confirmed.quantity)
        .ok_or("evidence fill quantity overflow")?;
    fills.insert(
        confirmed.id,
        FillEvidence {
            trade: confirmed.clone(),
            receive_ns: provenance.map(|p| p.0),
            source: provenance.map(|p| p.1.to_owned()),
            evidence_hash: provenance.map(|p| p.2.to_owned()),
        },
    );
    Ok(true)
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
    let wal_sha256 = file_sha256(wal)?;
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
            (|| -> Result<()> {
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
                    let prepare_ns = command_ids
                        .iter()
                        .filter_map(|id| after.commands.get(id).map(|intent| intent.created_ns))
                        .min();
                    episodes.insert(
                        episode_id,
                        Episode {
                            source_artifact_sha256: proposal.artifact_hash.clone(),
                            contract_sha256: controller::fingerprint(&before.config.contract)?,
                            mode: proposal.decision.state.mode,
                            action_id: id.to_owned(),
                            template_sha256: controller::fingerprint(template)?,
                            candidate_sha256: proposal.readiness.candidate_hash.clone(),
                            support_sha256: controller::fingerprint(&(
                                &proposal.identity,
                                &proposal.decision.state,
                                &proposal.plan,
                                &proposal.readiness.posterior_hash,
                                &proposal.readiness.resource_hash,
                                &proposal.readiness.terminal_hash,
                                &proposal.readiness.authorization_hash,
                                maturity_ns,
                            ))?,
                            decision_state_sha256: controller::fingerprint(
                                &proposal.decision.state,
                            )?,
                            frozen_proposal_sha256: controller::fingerprint(proposal)?,
                            pre_action_predictor: mm_core::learning::frozen_predictor(before)?,
                            selected_action_forecast:
                                match mm_core::learning::expand_selected_action(after, proposal) {
                                    Ok(Some(forecast)) => ActionForecast::Available(forecast),
                                    Ok(None) => ActionForecast::Unavailable {
                                        reason: "selected joint predictor unavailable".into(),
                                    },
                                    Err(reason) => ActionForecast::Unavailable { reason },
                                },
                            proposal_sequence: sequence,
                            decision_ns: proposal.now_ns,
                            expires_ns: proposal.expires_ns,
                            command_ids,
                            order_ids: order_ids.into_iter().collect(),
                            prepare_ns,
                            attempts: BTreeMap::new(),
                            receipts: BTreeMap::new(),
                            receipt_candidates: BTreeMap::new(),
                            outcomes: BTreeMap::new(),
                            resolved: BTreeSet::new(),
                            accepted: false,
                            rejected: false,
                            filled_quantity: 0,
                            fills: BTreeMap::new(),
                            partial_fill: false,
                            cancel_pending: false,
                            unknown_interval: false,
                            initial_wealth_atoms: if before.ledger.missing_fees() == 0 {
                                Some(before.ledger.trading_wealth(
                                    mark.price_atoms,
                                    before.config.contract.money_decimals,
                                )?)
                            } else {
                                None
                            },
                        },
                    );
                }

                Ok(())
            })()?;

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
                        episode.attempts.entry(*command_id).or_insert(*now_ns);
                    }
                }
                Event::Timeout { command_id } => {
                    if let Some(episode) = command_episode
                        .get(command_id)
                        .and_then(|id| episodes.get_mut(id))
                    {
                        episode.unknown_interval = true;
                    }
                }
                Event::Restart => {
                    for episode in episodes.values_mut() {
                        episode.unknown_interval = true;
                    }
                }
                _ => {}
            }
            // Inspect canonical frames and legacy direct events. Repeated
            // REST/WS trades and fee completion never add another Fill.
            let mut fills = Vec::new();
            let mut receipts = Vec::new();
            let mut marks = Vec::new();
            let frame = match event {
                Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => Some(frame),
                _ => None,
            };
            if let Some(frame) = frame {
                for fact in &frame.facts {
                    match fact {
                        Fact::Fill { order_id, trade } => fills.push((*order_id, trade.id)),
                        Fact::Receipt(receipt) => {
                            receipts.push((receipt, Some(frame.receive_ns)));
                        }
                        Fact::OrderTerminal {
                            receipt: Some(receipt),
                            ..
                        } => receipts.push((receipt, Some(frame.receive_ns))),
                        Fact::OfficialMark(mark) => marks.push(mark),
                        _ => {}
                    }
                }
            } else {
                match event {
                    Event::Fill { order_id, trade } => fills.push((*order_id, trade.id)),
                    Event::Receipt(receipt) => receipts.push((receipt, None)),
                    Event::OfficialMark(mark) => marks.push(mark),
                    _ => {}
                }
            }
            for (receipt, receive_ns) in receipts {
                if let Some(episode) = command_episode
                    .get(&receipt.command_id)
                    .and_then(|id| episodes.get_mut(id))
                {
                    episode
                        .receipt_candidates
                        .entry(receipt.command_id)
                        .and_modify(|candidate| {
                            if &candidate.0 == receipt && candidate.1.is_none() {
                                candidate.1 = receive_ns;
                            }
                        })
                        .or_insert((receipt.clone(), receive_ns));
                }
            }
            // A terminal cumulative receipt may arrive before its reported
            // executions are individually booked. Resolve only after Core has
            // installed the same receipt as canonical command state.
            for episode in episodes.values_mut() {
                let matched: Vec<_> = episode
                    .receipt_candidates
                    .iter()
                    .filter_map(|(command_id, (candidate, receive_ns))| {
                        let canonical = after
                            .commands
                            .get(command_id)
                            .and_then(|command| command.receipt.as_ref());
                        (canonical == Some(candidate)).then_some((
                            *command_id,
                            candidate.outcome,
                            *receive_ns,
                        ))
                    })
                    .collect();
                for (command_id, outcome, receive_ns) in matched {
                    episode.resolved.insert(command_id);
                    episode.outcomes.insert(command_id, outcome.into());
                    episode.accepted |= outcome == ReceiptOutcome::Accepted;
                    episode.rejected |= outcome == ReceiptOutcome::Rejected;
                    if let Some(receive_ns) = receive_ns {
                        episode.receipts.entry(command_id).or_insert(receive_ns);
                    }
                }
            }
            let mut seen_fills = BTreeSet::new();
            for (order_id, trade_id) in fills {
                if !seen_fills.insert(trade_id) {
                    continue;
                }
                let Some(trade) = after.ledger.recorded_trade(trade_id) else {
                    continue;
                };
                if before.ledger.recorded_trade(trade_id) == Some(trade) {
                    continue;
                }
                let Some(ids) = order_episodes.get(&order_id) else {
                    continue;
                };
                // An overlapping amendment cannot reuse one Fill as two
                // independent observations. Keep its attribution Unknown.
                for id in ids {
                    if let Some(episode) = episodes.get_mut(id) {
                        // The receipt time of a reconciliation query does not
                        // establish when its historic Fill happened. Without
                        // a verified covered interval it cannot identify this
                        // decision's conditional price or survival outcome.
                        episode.unknown_interval |= ids.len() > 1
                            || frame.is_none_or(|frame| frame.source == "private/history");
                    }
                }
                let owning_episode = ids
                    .iter()
                    .find(|id| {
                        episodes
                            .get(id)
                            .is_some_and(|episode| episode.fills.contains_key(&trade_id))
                    })
                    .or_else(|| ids.last())
                    .copied();
                let Some(episode) = owning_episode.and_then(|id| episodes.get_mut(&id)) else {
                    continue;
                };
                if record_fill(
                    &mut episode.fills,
                    &mut episode.filled_quantity,
                    trade,
                    before.ledger.recorded_trade(trade_id).is_none(),
                    frame.map(|frame| {
                        (
                            frame.receive_ns,
                            frame.source.as_str(),
                            frame.evidence_hash.as_str(),
                        )
                    }),
                )? {
                    episode.partial_fill |= after.orders.get(&order_id).is_some_and(|order| {
                        order.order.filled > 0 && order.order.filled < order.order.total
                    });
                }
            }
            for episode in episodes.values_mut() {
                observe_pending(episode, after);
            }

            for mark in marks {
                // A canonical frame is one atomic transition. An earlier mark
                // inside that frame cannot label the final account as though
                // later same-frame facts had already been available at it.
                if after.official_mark.as_ref().is_none_or(|current| {
                    current.receive_ns != mark.receive_ns || current.price_atoms != mark.price_atoms
                }) {
                    count(&mut refused, "mark_not_final_canonical_frame_state");
                    continue;
                }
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
                    let missing_fee_fills = episode
                        .fills
                        .values()
                        .filter(|fill| fill.trade.fee.is_none())
                        .count() as u64;
                    let mut fee_atoms = 0i128;
                    let mut fee_residual = 0i128;
                    for fill in episode.fills.values() {
                        if let Some(fee) = fill.trade.fee {
                            fee_atoms =
                                fee_atoms.checked_add(fee).ok_or("evidence fee overflow")?;
                            fee_residual = fee_residual
                                .checked_add(fill.trade.fee_residual)
                                .ok_or("evidence fee residual overflow")?;
                        }
                    }
                    let identified = commands_resolved
                        && !episode.unknown_interval
                        && missing_fee_fills == 0
                        && episode.attempts.len() == episode.command_ids.len();
                    if !commands_resolved {
                        count(&mut refused, "unresolved_command_at_maturity");
                    }
                    if episode.unknown_interval {
                        count(&mut refused, "unknown_execution_interval");
                    }
                    if missing_fee_fills != 0 {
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
                    let completely_filled = !episode.order_ids.is_empty()
                        && episode.order_ids.iter().all(|id| {
                            after.orders.get(id).is_some_and(|o| {
                                o.order.filled == o.order.total && o.order.terminal
                            })
                        });
                    let censoring = if completely_filled {
                        Censoring::Filled
                    } else if active {
                        Censoring::ActiveAtMaturity
                    } else if episode
                        .outcomes
                        .values()
                        .any(|outcome| *outcome == CommandOutcome::AmendCancelled)
                        && !episode.accepted
                    {
                        Censoring::AmendCancelled
                    } else if episode.rejected && !episode.accepted {
                        Censoring::Rejected
                    } else {
                        Censoring::Closed
                    };
                    let first_attempt_ns = episode.attempts.values().copied().min();
                    let last_receipt_ns = episode.receipts.values().copied().max();
                    let notification_latency_ns = if episode.receipts.len()
                        == episode.command_ids.len()
                        && episode.command_ids.iter().all(|id| {
                            match (episode.attempts.get(id), episode.receipts.get(id)) {
                                (Some(attempt), Some(receipt)) => receipt >= attempt,
                                _ => false,
                            }
                        }) {
                        first_attempt_ns
                            .zip(last_receipt_ns)
                            .and_then(|(start, end)| end.checked_sub(start))
                    } else {
                        None
                    };
                    observations.push(Observation {
                        source_artifact_sha256: episode.source_artifact_sha256,
                        contract_sha256: episode.contract_sha256,
                        mode: episode.mode,
                        action_id: episode.action_id,
                        template_sha256: episode.template_sha256,
                        candidate_sha256: episode.candidate_sha256,
                        support_sha256: episode.support_sha256,
                        decision_state_sha256: episode.decision_state_sha256,
                        frozen_proposal_sha256: episode.frozen_proposal_sha256,
                        pre_action_predictor: episode.pre_action_predictor,
                        selected_action_forecast: episode.selected_action_forecast,
                        proposal_sequence: episode.proposal_sequence,
                        decision_ns: episode.decision_ns,
                        expires_ns: episode.expires_ns,
                        command_ids: episode.command_ids,
                        command_outcomes: episode.outcomes.into_iter().collect(),
                        order_ids: episode.order_ids,
                        prepare_ns: episode.prepare_ns,
                        first_attempt_ns,
                        last_receipt_ns,
                        notification_latency_ns,
                        commands_resolved,
                        attempted_commands: episode.attempts.len() as u64,
                        filled_quantity: episode.filled_quantity,
                        fills: episode.fills.into_values().collect(),
                        partial_fill: episode.partial_fill,
                        cancel_pending: episode.cancel_pending,
                        unknown_interval: episode.unknown_interval,
                        fee_atoms,
                        fee_residual,
                        missing_fee_fills,
                        mature_ns: mark.receive_ns,
                        mature_mark_atoms: mark.price_atoms,
                        net_wealth_atoms: if after.ledger.missing_fees() == 0 {
                            episode
                                .initial_wealth_atoms
                                .map(|initial| {
                                    after
                                        .ledger
                                        .trading_wealth(
                                            mark.price_atoms,
                                            after.config.contract.money_decimals,
                                        )?
                                        .checked_sub(initial)
                                        .ok_or_else(|| "evidence wealth overflow".to_string())
                                })
                                .transpose()?
                        } else {
                            None
                        },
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
    if file_sha256(wal)? != wal_sha256 {
        return Err(
            "Core WAL changed during action evidence export; use one stable committed snapshot"
                .into(),
        );
    }
    observations.sort_by_key(|observation| observation.decision_ns);
    Ok(Dataset {
        format: FORMAT.into(),
        wal_path: wal.display().to_string(),
        wal_sha256,
        maturity_ns,
        observations,
        refused,
        last_sequence: final_state.sequence,
        last_clock_ns: final_state.clock_ns,
        caveats: vec![
            "qualification evidence is real Core WAL history; it is not public queue inference, synthetic fill, replayed execution or simulated PnL".into(),
            "active orders at maturity retain an administrative endpoint category, not a certified at-risk survival likelihood; UNKNOWN intervals remain explicit and each component uses its own completeness requirements".into(),
            "the selected-action numerical next-observation distribution is reconstructed from its committed decision snapshot before outcomes; full maturity/censoring likelihood, continuous observation matching, terminal-g and future-loss bounds remain Unknown".into(),
        ],
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualificationPlan {
    pub minimum_train_samples: u64,
    pub minimum_holdout_samples: u64,
    /// Declared retrospective alarm limit only. It is not supplied as, and
    /// cannot be promoted into, a bound on future path losses.
    pub maximum_tail_loss_atoms: i128,
    pub valid_from_ns: u64,
    pub valid_until_ns: u64,
    pub maximum_evidence_age_ns: u64,
}

/// A descriptive comparison is not a qualification of the installed kernel.
/// The numerical next-observation forecast is not the maturity endpoint law
/// scored below; no future-loss proof or economic permission follows.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Score {
    pub evidence_summary: Option<ActionEvidenceSummary>,
    pub source_artifact_sha256: String,
    pub mode: usize,
    pub action_id: String,
    pub template_sha256: String,
    pub support_sha256: String,
    pub train_samples: u64,
    pub holdout_samples: u64,
    pub purged_training_samples: u64,
    pub overlapping_holdout_samples: u64,
    pub freeze_ns: Option<u64>,
    /// Historical observed mark-relative loss only. Never a future loss bound.
    pub worst_holdout_loss_atoms: Option<i128>,
    pub future_loss_bound_atoms: Option<i128>,
    pub components: Vec<ComponentReport>,
    pub refusal: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Component {
    SurvivalCensoring,
    PartialQuantity,
    CancelRace,
    Notification,
    FillConditionalPrice,
    NetWealth,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentReport {
    pub component: Component,
    pub support_sha256: String,
    pub data_sha256: String,
    pub train_samples: u64,
    pub holdout_samples: u64,
    pub train_fills: u64,
    pub holdout_fills: u64,
    pub train_outcome_counts: Vec<u64>,
    pub holdout_outcome_counts: Vec<u64>,
    pub outcome_classes: Vec<String>,
    /// Empirical training-only predictor versus declared uniform categories.
    /// These probabilities were NOT frozen by the source model before trade.
    pub diagnostic_comparison: Option<BoundedScoreComparison>,
    pub status: String,
    pub unknown_reasons: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundedScoreComparison {
    pub prediction_sha256: String,
    pub baseline_sha256: String,
    pub train_probabilities: Vec<f64>,
    pub baseline_probabilities: Vec<f64>,
    pub n: u64,
    pub mean_brier_score_gain: f64,
    /// Simultaneous, fixed-n conditional Hoeffding bound. Gain is in [-1,1].
    pub within_support_familywise_alpha: f64,
    pub component_alpha: f64,
    pub martingale_radius: f64,
    pub conditional_mean_gain_lower: f64,
    pub conditional_mean_gain_upper: f64,
    pub prospective_contract_verified: bool,
    pub scope: String,
}

fn brier(probability: &[f64], outcome: usize) -> Result<f64> {
    if probability.len() < 2
        || outcome >= probability.len()
        || probability
            .iter()
            .any(|p| !p.is_finite() || !(0.0..=1.0).contains(p))
        || (probability.iter().sum::<f64>() - 1.0).abs() > 1e-12
    {
        return Err("invalid categorical score probability or outcome".into());
    }
    Ok(0.5
        * probability
            .iter()
            .enumerate()
            .map(|(index, p)| (p - if index == outcome { 1.0 } else { 0.0 }).powi(2))
            .sum::<f64>())
}

/// Evaluates a bounded proper score with its conditional concentration bound.
/// For gains D_i in [-1,1], conditional Hoeffding and a union bound give
/// |mean(D_i-E[D_i|past])| <= sqrt(2 log(2/alpha)/n).
/// This controls the average conditional mean on the evaluated observations,
/// NOT a future unconditional mean, amount of wealth, or tail loss. Claiming
/// coverage also needs a prospectively fixed sample/alpha, predictable forecasts
/// and selection, and a nested filtration; the current WAL does not prove them.
fn compare_categories(train: &[u64], holdout: &[usize]) -> Result<Option<BoundedScoreComparison>> {
    let total: u64 = train.iter().sum();
    if total == 0 || holdout.is_empty() {
        return Ok(None);
    }
    let k = train.len();
    let probabilities: Vec<_> = train
        .iter()
        .map(|n| (*n as f64 + 0.5) / (total as f64 + 0.5 * k as f64))
        .collect();
    let baseline = vec![1.0 / k as f64; k];
    let gains = holdout
        .iter()
        .map(|outcome| Ok(brier(&baseline, *outcome)? - brier(&probabilities, *outcome)?))
        .collect::<Result<Vec<f64>>>()?;
    // Six prespecified component diagnostics; this is a reporting convention,
    // not evidence that the evaluation contract preceded the observations.
    let familywise_alpha = 0.05;
    let component_alpha = familywise_alpha / 6.0;
    let radius = (2.0_f64 * (2.0_f64 / component_alpha).ln() / gains.len() as f64).sqrt();
    let mean = gains.iter().sum::<f64>() / gains.len() as f64;
    Ok(Some(BoundedScoreComparison {
        prediction_sha256: controller::fingerprint(&("training_only_jeffreys_categorical_v1", train, &probabilities))?,
        baseline_sha256: controller::fingerprint(&("declared_uniform_categories_v1", &baseline))?,
        train_probabilities: probabilities,
        baseline_probabilities: baseline,
        n: gains.len() as u64,
        mean_brier_score_gain: mean,
        within_support_familywise_alpha: familywise_alpha,
        component_alpha,
        martingale_radius: radius,
        conditional_mean_gain_lower: (mean - radius).max(-1.0),
        conditional_mean_gain_upper: (mean + radius).min(1.0),
        prospective_contract_verified: false,
        scope: "NumericallyChecked diagnostic only: empirical training predictor; probability-category score, not original artifact validation. Conditional bound assumes predictable forecasts and inclusion, fixed n/alpha before outcomes, complete observation and nested filtration. No future distribution, economic advantage or loss bound is inferred.".into(),
    }))
}

fn outcome_classes(component: Component) -> Vec<String> {
    let labels: &[&str] = match component {
        Component::SurvivalCensoring => &[
            "fully_filled",
            "closed_by_maturity",
            "active_at_maturity",
            "rejected",
            "amend_cancelled",
        ],
        Component::PartialQuantity => &[
            "zero_observed_quantity",
            "positive_incomplete_quantity",
            "fully_filled_quantity",
        ],
        Component::CancelRace => &[
            "no_observed_cancel_or_amend_pending",
            "observed_cancel_or_amend_pending",
        ],
        Component::Notification => &[
            "all_canonical_responses_by_decision_expiry",
            "all_canonical_responses_after_decision_expiry",
        ],
        Component::FillConditionalPrice => &[
            "negative_quantity_weighted_fill_markout",
            "zero_quantity_weighted_fill_markout",
            "positive_quantity_weighted_fill_markout",
        ],
        Component::NetWealth => &[
            "negative_account_marked_change",
            "zero_account_marked_change",
            "positive_account_marked_change",
        ],
    };
    labels.iter().map(|s| (*s).to_owned()).collect()
}
fn component_outcome(row: &Observation, component: Component) -> Result<Option<usize>> {
    // A missing fee cannot erase a genuine Fill or its price label. Conversely,
    // an authoritative Fill does not certify complete no-message exposure.
    let execution_complete = row.commands_resolved
        && !row.unknown_interval
        && row.attempted_commands == row.command_ids.len() as u64;
    if matches!(
        component,
        Component::SurvivalCensoring | Component::PartialQuantity | Component::CancelRace
    ) && !execution_complete
    {
        return Ok(None);
    }
    if matches!(component, Component::FillConditionalPrice) && row.unknown_interval {
        return Ok(None);
    }
    Ok(match component {
        Component::SurvivalCensoring => Some(match row.censoring {
            Censoring::Filled => 0,
            Censoring::Closed => 1,
            Censoring::ActiveAtMaturity => 2,
            Censoring::Rejected => 3,
            Censoring::AmendCancelled => 4,
        }),
        Component::PartialQuantity => Some(if row.filled_quantity == 0 {
            0
        } else if row.censoring == Censoring::Filled {
            2
        } else {
            1
        }),
        Component::CancelRace => Some(usize::from(row.cancel_pending)),
        Component::Notification => row
            .notification_latency_ns
            .and_then(|_| row.last_receipt_ns)
            .map(|received| usize::from(received > row.expires_ns)),
        Component::FillConditionalPrice => {
            if row.fills.is_empty()
                || row.fills.iter().any(|fill| {
                    fill.receive_ns
                        .is_none_or(|ns| ns < row.decision_ns || ns > row.mature_ns)
                })
            {
                None
            } else {
                let sum = row.fills.iter().try_fold(0i128, |sum, fill| {
                    let marked = i128::from(row.mature_mark_atoms)
                        .checked_sub(i128::from(fill.trade.price))
                        .and_then(|difference| {
                            difference.checked_mul(i128::from(fill.trade.quantity))
                        })
                        .and_then(|amount| amount.checked_mul(i128::from(fill.trade.side)))
                        .ok_or("conditional markout overflow")?;
                    sum.checked_add(marked)
                        .ok_or("conditional markout sum overflow")
                })?;
                Some(if sum < 0 {
                    0
                } else if sum == 0 {
                    1
                } else {
                    2
                })
            }
        }
        Component::NetWealth => row.net_wealth_atoms.map(|wealth| {
            if wealth < 0 {
                0
            } else if wealth == 0 {
                1
            } else {
                2
            }
        }),
    })
}

fn component_report(
    component: Component,
    support: &str,
    train: &[&Observation],
    holdout: &[&Observation],
) -> Result<ComponentReport> {
    let classes = outcome_classes(component);
    let mut train_counts = vec![0; classes.len()];
    let mut holdout_counts = vec![0; classes.len()];
    let mut holdout_outcomes = Vec::new();
    for row in train {
        if let Some(outcome) = component_outcome(row, component)? {
            train_counts[outcome] += 1;
        }
    }
    for row in holdout {
        if let Some(outcome) = component_outcome(row, component)? {
            holdout_counts[outcome] += 1;
            holdout_outcomes.push(outcome);
        }
    }
    let train_samples = train_counts.iter().sum();
    let holdout_samples = holdout_counts.iter().sum();
    let train_fills = train.iter().filter(|row| row.filled_quantity > 0).count() as u64;
    let holdout_fills = holdout.iter().filter(|row| row.filled_quantity > 0).count() as u64;
    let detail = match component {
        Component::SurvivalCensoring => {
            "Endpoint categories are not a survival likelihood: actual effectiveness, at-risk intervals, policy cancellation hazards and censoring law are absent."
        }
        Component::PartialQuantity => {
            "Endpoint quantity categories do not score the full quantity distribution or shared partial-fill path; intervening policy and quantity support need frozen predictions."
        }
        Component::CancelRace => {
            "Observed pending state is not a cancel-race outcome; exchange effectiveness and hidden competing Fill timing remain unknown."
        }
        Component::Notification => {
            "Command response completion is not private Fill notification or venue effectiveness; missing receive times and per-command source/coverage need an observation law."
        }
        Component::FillConditionalPrice => {
            "One quantity-weighted sign per episode avoids repeating its common price label. Maturity is decision-relative, not fixed after each Fill. It does not identify a conditional price distribution or price impact."
        }
        Component::NetWealth => {
            "Sign of account mark-to-market change is not an action-attributed or terminal liquidatable wealth distribution; existing inventory, concurrent actions, funding and exit path remain jointly required."
        }
    };
    let mut reasons = vec![
        "No component probability prediction, comparison baseline or sampling contract was durably frozen before action by the source artifact.".into(),
        detail.into(),
        "A retrospective diagnostic fit and its hash cannot supply statistical qualification, future support or a future loss bound.".into(),
    ];
    if train_samples == 0 || holdout_samples == 0 {
        reasons.push("No complete train/held-out observations for this component.".into());
    }
    if train_samples < train.len() as u64 || holdout_samples < holdout.len() as u64 {
        reasons.push("Outcome-dependent missingness/exclusion is not calibrated; a complete-case diagnostic has no verified coverage.".into());
    }
    if matches!(
        component,
        Component::PartialQuantity | Component::FillConditionalPrice | Component::NetWealth
    ) && (train_fills == 0 || holdout_fills == 0)
    {
        reasons.push(
            "No real own Fill in training or holdout; own-fill economics is unidentified.".into(),
        );
    }
    Ok(ComponentReport {
        component,
        support_sha256: support.into(),
        data_sha256: controller::fingerprint(&(component, support, train, holdout))?,
        train_samples,
        holdout_samples,
        train_fills,
        holdout_fills,
        diagnostic_comparison: compare_categories(&train_counts, &holdout_outcomes)?,
        train_outcome_counts: train_counts,
        holdout_outcome_counts: holdout_counts,
        outcome_classes: classes,
        status: "Unknown".into(),
        unknown_reasons: reasons,
    })
}

/// Report component-specific, out-of-time descriptive comparisons. No amount
/// of success on a marginal endpoint comparison can create action economics.
/// Each exact causal support is separate; training labels crossing the first
/// held-out decision are purged, and overlapping held-out intervals reported.
/// The selected-action next-observation forecast is retained separately from
/// these maturity endpoint labels. Their horizons and observation measures are
/// not interchangeable; a future risk certificate remains a separate contract.
pub fn score(
    dataset: &Dataset,
    holdout_fraction: f64,
    plan: &QualificationPlan,
) -> Result<Vec<Score>> {
    if dataset.format != FORMAT
        || dataset.maturity_ns == 0
        || !(0.0 < holdout_fraction && holdout_fraction < 1.0)
        || plan.minimum_train_samples == 0
        || plan.minimum_holdout_samples == 0
        || plan.maximum_tail_loss_atoms < 0
        || plan.valid_from_ns >= plan.valid_until_ns
        || plan.maximum_evidence_age_ns == 0
    {
        return Err("invalid action qualification scoring contract".into());
    }
    let mut groups: BTreeMap<(String, usize, String, String, String), Vec<&Observation>> =
        BTreeMap::new();
    let mut identities = BTreeSet::new();
    for observation in &dataset.observations {
        if observation.proposal_sequence == 0
            || observation.proposal_sequence > dataset.last_sequence
            || observation.mature_ns > dataset.last_clock_ns
            || observation
                .decision_ns
                .checked_add(dataset.maturity_ns)
                .is_none_or(|earliest| observation.mature_ns < earliest)
        {
            return Err(
                "action evidence maturity or proposal lies outside the declared Core cut".into(),
            );
        }
        if let Some(predictor) = &observation.pre_action_predictor {
            predictor.validate()?;
            if predictor.artifact_sha256 != observation.source_artifact_sha256
                || predictor.information.mode != observation.mode
            {
                return Err("action evidence predictor differs from decision model or mode".into());
            }
        }
        match &observation.selected_action_forecast {
            ActionForecast::Unavailable { reason } if reason.is_empty() => {
                return Err("action forecast unavailable without reason".into());
            }
            ActionForecast::Unavailable { .. } => {}
            ActionForecast::Available(forecast) => {
                let frozen = &forecast.frozen;
                frozen.predictor.validate()?;
                frozen.plan.validate()?;
                if frozen.schema != 1
                    || frozen.core_sequence != observation.proposal_sequence
                    || frozen.proposal_sha256 != observation.frozen_proposal_sha256
                    || frozen.predictor.artifact_sha256 != observation.source_artifact_sha256
                    || frozen
                        .plan
                        .commands
                        .iter()
                        .map(|c| c.id)
                        .collect::<Vec<_>>()
                        != observation.command_ids
                    || !frozen.review_time.is_finite()
                    || frozen.review_time <= frozen.predictor.posterior.time
                    || frozen.review_time > frozen.predictor.terminal_time
                    || forecast.outcomes.is_empty()
                    || forecast
                        .operator_error
                        .is_some_and(|e| !e.is_finite() || e < 0.0)
                {
                    return Err("selected-action forecast identity or support mismatch".into());
                }
                let duration = frozen.review_time - frozen.predictor.posterior.time;
                let mut total = 0.0;
                for outcome in &forecast.outcomes {
                    if !outcome.probability.is_finite()
                        || outcome.probability <= 0.0
                        || !outcome.duration.is_finite()
                        || outcome.duration <= 0.0
                        || outcome.duration > duration
                        || !outcome.expected_incremental_wealth.is_finite()
                        || outcome.posterior.time <= frozen.predictor.posterior.time
                        || outcome.posterior.time > frozen.review_time
                    {
                        return Err("invalid selected-action outcome".into());
                    }
                    total += outcome.probability;
                }
                if !total.is_finite() || (total - 1.0).abs() > 1e-9 {
                    return Err("selected-action forecast mass does not sum to one".into());
                }
            }
        }
        let mut outcome_commands = BTreeSet::new();
        if observation.command_outcomes.iter().any(|(command_id, _)| {
            !observation.command_ids.contains(command_id) || !outcome_commands.insert(*command_id)
        }) || observation.commands_resolved
            && outcome_commands.len() != observation.command_ids.len()
        {
            return Err("action evidence command outcomes do not match command identities".into());
        }
        let mut fill_ids = BTreeSet::new();
        let mut actual_quantity = 0i64;
        let mut actual_fee = 0i128;
        let mut actual_fee_residual = 0i128;
        let mut missing_fee = 0u64;
        for fill in &observation.fills {
            if !fill_ids.insert(fill.trade.id)
                || fill.trade.quantity <= 0
                || fill.trade.price <= 0
                || ![-1, 1].contains(&fill.trade.side)
                || fill
                    .receive_ns
                    .is_some_and(|ns| ns < observation.decision_ns || ns > observation.mature_ns)
                || fill.receive_ns.is_some()
                    && (fill.source.as_ref().is_none_or(|s| s.is_empty())
                        || fill.evidence_hash.as_ref().is_none_or(|h| {
                            h.len() != 64 || !h.bytes().all(|b| b.is_ascii_hexdigit())
                        }))
            {
                return Err("invalid or duplicated Fill evidence identity".into());
            }
            actual_quantity = actual_quantity
                .checked_add(fill.trade.quantity)
                .ok_or("Fill quantity overflow")?;
            if let Some(fee) = fill.trade.fee {
                actual_fee = actual_fee.checked_add(fee).ok_or("Fill fee overflow")?;
                actual_fee_residual = actual_fee_residual
                    .checked_add(fill.trade.fee_residual)
                    .ok_or("Fill fee residual overflow")?;
            } else {
                missing_fee += 1;
            }
        }
        if !identities.insert(observation.proposal_sequence)
            || observation.mature_mark_atoms <= 0
            || observation.expires_ns <= observation.decision_ns
            || observation.command_ids.is_empty()
            || actual_quantity != observation.filled_quantity
            || actual_fee != observation.fee_atoms
            || actual_fee_residual != observation.fee_residual
            || missing_fee != observation.missing_fee_fills
            || observation.attempted_commands > observation.command_ids.len() as u64
            || [
                &observation.support_sha256,
                &observation.decision_state_sha256,
                &observation.frozen_proposal_sha256,
            ]
            .iter()
            .any(|hash| hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err("invalid or duplicated causal action observation".into());
        }
        groups
            .entry((
                observation.source_artifact_sha256.clone(),
                observation.mode,
                observation.action_id.clone(),
                observation.template_sha256.clone(),
                observation.support_sha256.clone(),
            ))
            .or_default()
            .push(observation);
    }
    let mut scores = Vec::new();
    for ((source_artifact_sha256, mode, action_id, template_sha256, support_sha256), mut rows) in
        groups
    {
        rows.sort_by_key(|row| (row.decision_ns, row.proposal_sequence));
        // A singleton is valid audit data, never a panic or a fictitious split.
        let split = if rows.len() < 2 {
            rows.len()
        } else {
            (((rows.len() as f64) * (1.0 - holdout_fraction)).floor() as usize)
                .clamp(1, rows.len() - 1)
        };
        let (raw_train, holdout) = rows.split_at(split);
        let freeze_ns = holdout.first().map(|row| row.decision_ns);
        let train: Vec<_> = raw_train
            .iter()
            .copied()
            .filter(|row| freeze_ns.is_some_and(|cut| row.mature_ns < cut))
            .collect();
        let purged_training_samples = (raw_train.len() - train.len()) as u64;
        let mut maximum_previous_maturity = None;
        let mut overlapping_holdout_samples = 0;
        for row in holdout {
            if maximum_previous_maturity.is_some_and(|last| last >= row.decision_ns) {
                overlapping_holdout_samples += 1;
            }
            maximum_previous_maturity = Some(
                maximum_previous_maturity
                    .map_or(row.mature_ns, |last: u64| last.max(row.mature_ns)),
            );
        }
        let mut reasons = vec!["component forecasts were not frozen before outcomes; action economics and future loss bound are Unknown".to_string()];
        if train.len() < plan.minimum_train_samples as usize {
            reasons.push("insufficient mature pre-holdout training observations".into());
        }
        if holdout.len() < plan.minimum_holdout_samples as usize {
            reasons.push("insufficient held-out observations".into());
        }
        if overlapping_holdout_samples > 0 {
            reasons.push("overlapping held-out outcomes do not establish the required nested scoring filtration".into());
        }
        let freshest = rows.iter().map(|row| row.mature_ns).max().unwrap_or(0);
        if freshest > plan.valid_from_ns
            || plan.valid_from_ns.saturating_sub(freshest) > plan.maximum_evidence_age_ns
        {
            reasons.push("evidence is immature or stale at proposed qualification start".into());
        }
        let worst_loss = holdout
            .iter()
            .filter_map(|row| row.net_wealth_atoms)
            .map(|wealth| {
                wealth
                    .checked_neg()
                    .map(|loss| loss.max(0))
                    .ok_or_else(|| "historical observed loss overflow".to_string())
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .max();
        if worst_loss.is_some_and(|loss| loss > plan.maximum_tail_loss_atoms) {
            reasons.push("historical observed loss exceeded the declared limit; passing it would still not prove a future bound".into());
        }
        let components = [
            Component::SurvivalCensoring,
            Component::PartialQuantity,
            Component::CancelRace,
            Component::Notification,
            Component::FillConditionalPrice,
            Component::NetWealth,
        ]
        .into_iter()
        .map(|component| component_report(component, &support_sha256, &train, holdout))
        .collect::<Result<_>>()?;
        scores.push(Score {
            evidence_summary: None,
            source_artifact_sha256,
            mode,
            action_id,
            template_sha256,
            support_sha256,
            train_samples: train.len() as u64,
            holdout_samples: holdout.len() as u64,
            purged_training_samples,
            overlapping_holdout_samples,
            freeze_ns,
            worst_holdout_loss_atoms: worst_loss,
            future_loss_bound_atoms: None,
            components,
            refusal: Some(reasons.join("; ")),
        });
    }
    Ok(scores)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(sequence: u64, decision_ns: u64, mature_ns: u64) -> Observation {
        Observation {
            source_artifact_sha256: "1".repeat(64),
            contract_sha256: "2".repeat(64),
            mode: 0,
            action_id: "fixed_fixture_action".into(),
            template_sha256: "3".repeat(64),
            candidate_sha256: "4".repeat(64),
            support_sha256: "5".repeat(64),
            decision_state_sha256: "6".repeat(64),
            frozen_proposal_sha256: "7".repeat(64),
            pre_action_predictor: None,
            selected_action_forecast: ActionForecast::Unavailable {
                reason: "no selected forecast in test fixture".into(),
            },
            proposal_sequence: sequence,
            decision_ns,
            expires_ns: decision_ns + 5,
            command_ids: vec![sequence],
            command_outcomes: vec![(sequence, CommandOutcome::Accepted)],
            order_ids: vec![sequence],
            prepare_ns: Some(decision_ns),
            first_attempt_ns: Some(decision_ns),
            last_receipt_ns: Some(decision_ns + 1),
            notification_latency_ns: Some(1),
            commands_resolved: true,
            attempted_commands: 1,
            filled_quantity: 0,
            fills: vec![],
            partial_fill: false,
            cancel_pending: false,
            unknown_interval: false,
            fee_atoms: 0,
            fee_residual: 0,
            missing_fee_fills: 0,
            mature_ns,
            mature_mark_atoms: 100,
            net_wealth_atoms: Some(0),
            censoring: Censoring::ActiveAtMaturity,
            identified: true,
        }
    }
    fn dataset(observations: Vec<Observation>) -> Dataset {
        Dataset {
            format: FORMAT.into(),
            wal_path: "fixed-input-invariant".into(),
            wal_sha256: "8".repeat(64),
            maturity_ns: 2,
            observations,
            refused: BTreeMap::new(),
            last_sequence: 100,
            last_clock_ns: 1000,
            caveats: vec![],
        }
    }
    fn plan() -> QualificationPlan {
        QualificationPlan {
            minimum_train_samples: 1,
            minimum_holdout_samples: 1,
            maximum_tail_loss_atoms: 0,
            valid_from_ns: 1000,
            valid_until_ns: 2000,
            maximum_evidence_age_ns: 1000,
        }
    }
    #[test]
    fn all_unfilled_diagnostics_never_create_economic_or_future_loss_qualification() {
        let evidence = dataset((1..=20).map(|i| row(i, i * 10, i * 10 + 2)).collect());
        let scores = score(&evidence, 0.5, &plan()).unwrap();
        assert_eq!(scores.len(), 1);
        let score = &scores[0];
        assert!(score.evidence_summary.is_none());
        assert!(score.future_loss_bound_atoms.is_none());
        assert_eq!(score.worst_holdout_loss_atoms, Some(0));
        let price = score
            .components
            .iter()
            .find(|c| c.component == Component::FillConditionalPrice)
            .unwrap();
        assert_eq!(price.holdout_samples, 0);
        assert!(price.diagnostic_comparison.is_none());
        assert!(
            score
                .components
                .iter()
                .all(|component| component.status == "Unknown")
        );
        let survival = &score.components[0];
        let comparison = survival.diagnostic_comparison.as_ref().unwrap();
        assert!(comparison.mean_brier_score_gain > 0.0);
        assert!(!comparison.prospective_contract_verified);
    }
    #[test]
    fn immature_training_labels_purge_and_singleton_cannot_panic() {
        let evidence = dataset(vec![
            row(1, 10, 80),
            row(2, 20, 22),
            row(3, 30, 32),
            row(4, 40, 42),
        ]);
        let scores = score(&evidence, 0.5, &plan()).unwrap();
        assert_eq!(scores[0].purged_training_samples, 1);
        assert_eq!(scores[0].train_samples, 1);
        let singleton = score(&dataset(vec![row(1, 10, 12)]), 0.5, &plan()).unwrap();
        assert_eq!(singleton[0].holdout_samples, 0);
        assert!(singleton[0].evidence_summary.is_none());
    }
    #[test]
    fn exact_support_domains_are_never_pooled() {
        let mut second = row(2, 20, 22);
        second.support_sha256 = "9".repeat(64);
        assert_eq!(
            score(&dataset(vec![row(1, 10, 12), second]), 0.5, &plan())
                .unwrap()
                .len(),
            2
        );
    }
    #[test]
    fn scoring_rejects_immature_labels_and_labels_outside_the_core_cut() {
        let valid = row(100, 998, 1000);
        assert!(score(&dataset(vec![valid.clone()]), 0.5, &plan()).is_ok());
        let mut missing_horizon = dataset(vec![valid.clone()]);
        missing_horizon.maturity_ns = 0;
        assert!(score(&missing_horizon, 0.5, &plan()).is_err());
        for invalid in [
            row(1, 10, 11),    // Before the declared maturity horizon.
            row(1, 999, 1001), // After the final Core clock.
            row(101, 10, 12),  // Beyond the final Core sequence.
            row(0, 10, 12),    // Not a committed proposal sequence.
        ] {
            assert!(score(&dataset(vec![invalid]), 0.5, &plan()).is_err());
        }
        let mut overflowing = dataset(vec![valid]);
        overflowing.observations[0].decision_ns = u64::MAX - 1;
        overflowing.observations[0].mature_ns = u64::MAX;
        overflowing.last_clock_ns = u64::MAX;
        assert!(score(&overflowing, 0.5, &plan()).is_err());
    }
    #[test]
    fn bounded_proper_scores_reject_invalid_probabilities() {
        assert_eq!(brier(&[1.0, 0.0], 0).unwrap(), 0.0);
        assert_eq!(brier(&[1.0, 0.0], 1).unwrap(), 1.0);
        assert!(brier(&[1.0, 1.0], 0).is_err());
        assert!(brier(&[f64::NAN, 0.0], 0).is_err());
        let comparison = compare_categories(&[10, 0], &[0, 1]).unwrap().unwrap();
        assert!(comparison.conditional_mean_gain_lower >= -1.0);
        assert!(comparison.conditional_mean_gain_upper <= 1.0);
    }
    #[test]
    fn missing_fee_does_not_erase_quantity_but_wealth_remains_unknown() {
        let mut observation = row(1, 10, 12);
        observation.missing_fee_fills = 1;
        observation.identified = false;
        observation.filled_quantity = 1;
        observation.net_wealth_atoms = None;
        assert_eq!(
            component_outcome(&observation, Component::PartialQuantity).unwrap(),
            Some(1)
        );
        assert_eq!(
            component_outcome(&observation, Component::NetWealth).unwrap(),
            None
        );
    }
    #[test]
    fn canonical_duplicate_and_late_fee_preserve_one_fill_and_first_source() {
        let mut fills = BTreeMap::new();
        let mut quantity = 0;
        let mut trade = mm_core::ledger::Trade {
            symbol: "BTCUSDC".into(),
            id: 7,
            side: 1,
            price: 100,
            quantity: 2,
            fee: None,
            fee_residual: 0,
        };
        assert!(
            record_fill(
                &mut fills,
                &mut quantity,
                &trade,
                true,
                Some((10, "private/ws", "original"))
            )
            .unwrap()
        );
        assert!(
            !record_fill(
                &mut fills,
                &mut quantity,
                &trade,
                false,
                Some((20, "private/history", "duplicate"))
            )
            .unwrap()
        );
        trade.fee = Some(3);
        trade.fee_residual = -4;
        assert!(
            !record_fill(
                &mut fills,
                &mut quantity,
                &trade,
                false,
                Some((30, "private/history", "fee"))
            )
            .unwrap()
        );
        assert_eq!(quantity, 2);
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[&7].trade.fee, Some(3));
        assert_eq!(fills[&7].trade.fee_residual, -4);
        assert_eq!(fills[&7].receive_ns, Some(10));
        assert_eq!(fills[&7].source.as_deref(), Some("private/ws"));
        trade.quantity = 3;
        assert!(record_fill(&mut fills, &mut quantity, &trade, false, None).is_err());
    }
}
