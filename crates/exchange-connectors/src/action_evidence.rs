//! Offline extraction of source-scoped diagnostics from the Core WAL.
//! Public marks can label an endpoint, never supply an own execution. A valid
//! chain proves local replay consistency, not the external origin of its bytes.
use crate::Result;
use mm_core::{
    engine::{Engine, Event, Receipt, ReceiptOutcome, State},
    input::{Fact, Frame, PublicStream},
    joint::{control::Action, controller, qvi::Choice, qvi_runtime::ActionEvidenceSummary},
    journal::{Journal, TailPolicy},
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

pub mod coverage;
pub mod dispatch;
pub mod paired_coverage;
pub mod paired_calibration;
mod settled_cycle;
pub use settled_cycle::{FrozenPair, InitialExposure, Outcome as SettledCycleOutcome, UnsettledPair};

pub const FORMAT: &str = "mm-action-evidence-v9";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PrivateFillSource {
    Notification,
    Reconciliation,
}

pub(crate) fn private_fill_source(source: &str) -> Option<PrivateFillSource> {
    match source {
        "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE" => {
            Some(PrivateFillSource::Notification)
        }
        "private/history" | "private/order-query" => Some(PrivateFillSource::Reconciliation),
        _ => None,
    }
}

pub(crate) fn evidence_frame(event: &Event) -> Option<&Frame> {
    match event {
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => Some(frame),
        _ => None,
    }
}

// Adapter binding is an explicit live/demo discriminator; the opaque hash
// alone has no meaning until recomputed with the frame deployment and account.
pub(crate) fn live_frame_binding(state: &State, frame: &Frame) -> Result<bool> {
    let expected = controller::fingerprint(&(
        crate::Venue::Binance,
        crate::Environment::Live,
        &frame.run_id,
        &state.config.contract.identity.account,
        &state.config.contract.identity.instrument,
    ))?;
    Ok(frame.identity == state.config.contract.identity
        && state.adapter_binding.as_deref() == Some(expected.as_str()))
}

pub(crate) fn official_mark_frame(frame: &Frame) -> bool {
    frame.source == PublicStream::Mark.source()
        && frame.facts.iter().any(|fact| {
            matches!(fact, Fact::PublicObservation(observation)
                if observation.environment.as_deref() == Some("live")
                    && observation.validate(frame).is_ok())
        })
}

pub(crate) fn same_mark(
    a: &mm_core::facts::OfficialMark,
    b: &mm_core::facts::OfficialMark,
) -> bool {
    a.receive_ns == b.receive_ns && a.price_atoms == b.price_atoms
}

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
    /// Boundaries indexed from the dispatch replay within this maturity
    /// episode. Conditional forecasts reside in the dispatch records.
    pub attempts: Vec<AttemptEvidence>,
    pub proposal_wal_sequence: u64,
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
    /// Historical all-component completeness summary. Component diagnostics use
    /// their own observation requirements; this flag is never qualification.
    pub identified: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ActionForecast {
    Available(Box<mm_core::learning::AttemptedActionForecast>),
    Unavailable { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptEvidence {
    pub command_id: u64,
    pub wal_sequence: u64,
    pub core_sequence: u64,
    pub attempt_ns: u64,
}

// A missing predictor field is a schema error; explicit null means the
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
pub struct FillBooking {
    pub post_command_id: u64,
    pub order_id: u64,
    pub wal_sequence: u64,
    pub original_exposure_known: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillEvidence {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub booking: Option<FillBooking>,
    pub trade: mm_core::ledger::Trade,
    /// None for a standalone Fill without a Core receive time.
    pub receive_ns: Option<u64>,
    pub source: Option<String>,
    pub evidence_hash: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dataset {
    pub format: String,
    /// Present in v9, including a genuinely empty frozen cut.
    pub decision_scopes: Option<BTreeMap<u64, coverage::DecisionScope>>,
    pub p2_evidence: Option<coverage::Report>,
    pub wal_path: String,
    /// Hash of the frozen committed chain head, including continuation segments.
    pub wal_sha256: String,
    pub maturity_ns: u64,
    pub observations: Vec<Observation>,
    /// Terminal-reconciled cycles with flat cash or inventory-marked starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub settled_cycles: Vec<SettledCycleOutcome>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unsettled_pairs: Vec<UnsettledPair>,
    /// Dispatch evidence is emitted independently of markout maturity.
    pub dispatch: Vec<dispatch::Observation>,
    pub refused: BTreeMap<String, u64>,
    pub last_wal_sequence: u64,
    pub last_sequence: u64,
    pub last_clock_ns: u64,
    pub caveats: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    proposal_wal_sequence: u64,
    proposal_sequence: u64,
    decision_ns: u64,
    expires_ns: u64,
    command_ids: Vec<u64>,
    order_ids: Vec<u64>,
    post_commands: BTreeMap<u64, u64>, // new order id -> command id
    prepare_ns: Option<u64>,
    attempts: BTreeMap<u64, AttemptEvidence>,
    receipts: BTreeMap<u64, u64>,
    receipt_candidates: BTreeMap<u64, Vec<(Receipt, Option<u64>)>>,
    transport_hashes: BTreeMap<u64, String>,
    outcomes: BTreeMap<u64, CommandOutcome>,
    resolved: BTreeSet<u64>,
    accepted: bool,
    rejected: bool,
    filled_quantity: i64,
    fills: BTreeMap<u64, FillEvidence>,
    partial_fill: bool,
    cancel_pending: bool,
    unknown_interval: bool,
    // High-water receive time of evidence reflected in this endpoint. Core
    // apply order does not impose receive-time order across independent feeds.
    execution_cut_ns: u64,

    initial_wealth_atoms: Option<i128>,
}

/// Apply a canonical ledger change. A fee completion belongs to the original
/// Fill, retaining that Fill's first receive/source identity and quantity.
fn record_fill(
    fills: &mut BTreeMap<u64, FillEvidence>,
    quantity: &mut i64,
    confirmed: &mm_core::ledger::Trade,
    first_ledger_observation: bool,
    provenance: (u64, &str, &str),
    booking: FillBooking,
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
            booking: Some(booking),
            receive_ns: Some(provenance.0),
            source: Some(provenance.1.to_owned()),
            evidence_hash: Some(provenance.2.to_owned()),
        },
    );
    Ok(true)
}

fn count(map: &mut BTreeMap<String, u64>, reason: &str) {
    *map.entry(reason.to_owned()).or_default() += 1;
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

fn observe_orders(episode: &mut Episode, before: &State, after: &State, evidence_ns: u64) {
    for id in &episode.order_ids {
        let previous = before.orders.get(id);
        let current = after.orders.get(id);
        let endpoint = |order: &mm_core::engine::ManagedOrder| {
            (
                order.order.total,
                order.order.filled,
                order.order.terminal,
                order.order.pending,
            )
        };
        if previous.map(endpoint) != current.map(endpoint) {
            episode.execution_cut_ns = episode.execution_cut_ns.max(evidence_ns);
        }
        let Some(order) = current else { continue };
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
    // Freeze an exact *chain* cut, not just the bytes of segment zero. The
    // replay below refuses missing history and edits to any retained segment.
    let mut reader = Journal::reader_with_policy(wal, maximum_record_bytes, policy)?;
    for entry in reader.by_ref() {
        entry?;
    }
    let (next, chain_hash) = reader.head();
    let cut = next.checked_sub(1).ok_or("invalid Core WAL head")?;
    let ignored_torn_tail = reader.torn().is_some();
    drop(reader);
    let (mut dataset, _) = export_through(
        wal,
        maximum_record_bytes,
        cut,
        chain_hash,
        maturity_ns,
        usize::MAX,
        |_, _, _, _| Ok(()),
    )?;
    if ignored_torn_tail {
        count(&mut dataset.refused, "ignored_uncommitted_torn_tail");
    }
    Ok(dataset)
}

pub(crate) fn export_through(
    wal: &Path,
    maximum_record_bytes: usize,
    cut: u64,
    chain_hash: [u8; 32],
    maturity_ns: u64,
    maximum_commands: usize,
    visit: impl FnMut(u64, &State, &Event, &State) -> Result<()>,
) -> Result<(Dataset, State)> {
    let mut progress = ExportProgress::default();
    let dataset = export_from(
        wal,
        maximum_record_bytes,
        cut,
        chain_hash,
        maturity_ns,
        maximum_commands,
        &mut progress,
        visit,
    )?;
    let (state, ..) = progress.position.ok_or("missing export position")?;
    Ok((dataset, std::sync::Arc::unwrap_or_clone(state)))
}

/// Everything an own-order evidence export has accumulated from the Core
/// journal up to a cut, and the kernel state at that cut: the next export
/// of the same journal continues from there instead of replaying it from
/// its first record. A progress whose export failed is empty again, so the
/// next one starts from the beginning; nothing is carried from a failure.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct ExportProgress {
    decision_scopes: BTreeMap<u64, coverage::DecisionScope>,
    dispatch: dispatch::Replay,
    settled_cycles: settled_cycle::Replay,
    episodes: BTreeMap<u64, Episode>,
    command_episode: BTreeMap<u64, u64>,
    order_episodes: BTreeMap<u64, BTreeSet<u64>>,
    observations: Vec<Observation>,
    refused: BTreeMap<String, u64>,
    official_mark: Option<mm_core::facts::OfficialMark>,
    live_binding: bool,
    private_ws_epoch: Option<u64>,
    ledger_cut_ns: u64,
    /// The kernel state after record `.1`, whose chain hash is `.2`, and
    /// the maturity the accumulated evidence was judged under.
    #[serde(default)]
    wal_position: Option<mm_core::journal::ReadPosition>,
    position: Option<(std::sync::Arc<State>, u64, [u8; 32], u64)>,
}

impl ExportProgress {
    pub(crate) fn state_at(&self, cut: (u64, [u8; 32])) -> Option<&std::sync::Arc<State>> {
        let (state, sequence, hash, _) = self.position.as_ref()?;
        ((*sequence, *hash) == cut).then_some(state)
    }
    pub(crate) fn bookmark(&self) -> Option<(u64, [u8; 32], mm_core::journal::ReadPosition)> {
        let (sequence, hash, _) = self.cut()?;
        Some((sequence, hash, self.wal_position?))
    }
    pub(crate) fn cut(&self) -> Option<(u64, [u8; 32], u64)> {
        self.position.as_ref().map(|(_, sequence, hash, maturity)| (*sequence, *hash, *maturity))
    }
}

/// `export_through` continuing `progress` (empty: from the journal's first
/// record). The result is the same dataset a full replay through `cut`
/// gives: the per-record work is the same closure on the same states, and
/// only the records after the previous cut are read into it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn export_from(
    wal: &Path,
    maximum_record_bytes: usize,
    cut: u64,
    chain_hash: [u8; 32],
    maturity_ns: u64,
    maximum_commands: usize,
    progress: &mut ExportProgress,
    visit: impl FnMut(u64, &State, &Event, &State) -> Result<()>,
) -> Result<Dataset> {
    if progress.cut() != Some((cut, chain_hash, maturity_ns)) {
        advance_from(wal, maximum_record_bytes, cut, chain_hash, maturity_ns, maximum_commands, progress, visit)?;
    }
    let final_state = progress.position.as_ref().ok_or("missing export position")?.0.as_ref();
    // The dataset is made from copies: what is accumulated stays as the
    // replay left it, for the next export to continue.
    let mut refused_now = progress.refused.clone();
    if !progress.episodes.is_empty() {
        refused_now.insert("missing_mature_official_mark".into(), progress.episodes.len() as u64);
    }
    let mut observations = progress.observations.clone();
    observations.sort_by_key(|observation| observation.decision_ns);
    let (settled, unsettled_pairs) = progress.settled_cycles.clone().finish(cut, &mut refused_now);
    let mut dataset = Dataset {
        format: FORMAT.into(),
        decision_scopes: Some(progress.decision_scopes.clone()),
        p2_evidence: None,
        wal_path: wal.display().to_string(),
        wal_sha256: mm_core::journal::hex(&chain_hash),
        maturity_ns,
        observations,
        dispatch: progress.dispatch.clone().finish(cut, final_state),
        settled_cycles: settled,
        unsettled_pairs,
        refused: refused_now,
        last_wal_sequence: cut,
        last_sequence: final_state.sequence,
        last_clock_ns: final_state.clock_ns,
        caveats: vec![
            "Settled cycles record account cash and, for exposed starts, mark-relative trading wealth with final reconciliation. Selection, comparable baseline outcomes, intervention effects and unresolved tails still require separate coverage.".into(),
            "Live adapter binding and Core replay verify local consistency only; authenticated live-account origin and raw venue coverage require external verification. Public marks are valuation inputs, not executions.".into(),
            "Only private-sourced booked executions following the original durable Post attempt contribute Fill facts. Query results are reconciliation, not live notification or no-fill evidence; amended/cancelled exposure is not identified.".into(),
            "Maturity requires a committed live public mark in the decision's clock epoch that does not precede any included execution evidence. These local cut checks do not prove a cross-source delivery watermark or a complete survival path; active-at-maturity remains an administrative category.".into(),
            "Account marked wealth is withheld if execution evidence is incomplete or the booked ledger includes an arrival after the chosen mark. This is not action-attributed or terminal liquidatable wealth.".into(),
            "Dispatch rows report committed local intent transitions and administrative censoring independently of markout maturity. Aggregate frequencies do not identify a counterfactual dispatch law.".into(),
            "Each attempt forecast uses its own post-Attempt WAL state and ends at the next observation or review under the held flow. The forecast and maturity labels have different observation horizons.".into(),
        ],
    };
    dataset.p2_evidence = Some(coverage::derive(&dataset)?);
    Ok(dataset)
}

/// Advance labels and the physical WAL cursor without compiling an export.
#[allow(clippy::too_many_arguments)]
pub(crate) fn advance_from<'p>(
    wal: &Path,
    maximum_record_bytes: usize,
    cut: u64,
    chain_hash: [u8; 32],
    maturity_ns: u64,
    maximum_commands: usize,
    progress: &'p mut ExportProgress,
    mut visit: impl FnMut(u64, &State, &Event, &State) -> Result<()>,
) -> Result<&'p State> {
    advance_from_bookmarks(wal, maximum_record_bytes, cut, chain_hash, maturity_ns,
        maximum_commands, progress, |sequence, _, _, before, event, after| visit(sequence, before, event, after))
}

/// Update both market and execution learning from the same decoded WAL record.
#[allow(clippy::too_many_arguments)]
pub(crate) fn advance_from_bookmarks<'p>(
    wal: &Path,
    maximum_record_bytes: usize,
    cut: u64,
    chain_hash: [u8; 32],
    maturity_ns: u64,
    maximum_commands: usize,
    progress: &'p mut ExportProgress,
    mut visit: impl FnMut(u64, [u8; 32], mm_core::journal::ReadPosition, &State, &Event, &State) -> Result<()>,
) -> Result<&'p State> {
    // Taken out whole: an error below leaves `progress` empty.
    let ExportProgress {
        mut decision_scopes,
        mut dispatch,
        mut settled_cycles,
        mut episodes,
        mut command_episode,
        mut order_episodes,
        mut observations,
        mut refused,
        mut official_mark,
        mut live_binding,
        mut private_ws_epoch,
        mut ledger_cut_ns,
        mut wal_position,
        position,
    } = std::mem::take(progress);
    // Evidence judged under another maturity, or a cut behind the one
    // already reached, is not continued.
    let position = match position {
        Some((state, sequence, hash, judged)) if judged == maturity_ns && sequence <= cut => {
            Some((state, sequence, hash))
        }
        Some(_) => return advance_from_bookmarks(
            wal,
            maximum_record_bytes,
            cut,
            chain_hash,
            maturity_ns,
            maximum_commands,
            progress,
            visit,
        ),
        None => None,
    };
    let final_state = {
        let mut record = |sequence: u64, record_hash, bookmark, before: &State, event: &Event, after: &State| -> Result<()> {
            visit(sequence, record_hash, bookmark, before, event, after)?;
            settled_cycles.advance(sequence, before, event, after, live_binding, &mut refused)?;
            let durable_attempt = dispatch.advance(sequence, before, event, after)?;
            (|| -> Result<()> {
                if let Event::ContinuousDecision { proposal, .. } = event {
                    let Some(artifact) = before.continuous.as_ref() else {
                        count(&mut refused, "decision_without_installed_artifact");
                        return Ok(());
                    };
                    if proposal.artifact_hash != artifact.identity()?.0 {
                        return Err("decision artifact identity disagrees with Core state".into());
                    }
                    if !proposal.plan.commands.is_empty() {
                        dispatch.register(sequence, proposal, after)?;
                        if dispatch.len() > maximum_commands {
                            return Err("P2 dispatch capacity exceeded".into());
                        }
                    }
                    let Some(id) = action_id(&proposal.decision.choice) else {
                        return Ok(());
                    };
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
                    if !live_binding {
                        count(&mut refused, "live_environment_not_bound_to_canonical_mark");
                        return Ok(());
                    }
                    let Some(mark) = official_mark.as_ref().filter(|mark| {
                        before
                            .official_mark
                            .as_ref()
                            .is_some_and(|current| same_mark(mark, current))
                    }) else {
                        count(&mut refused, "decision_without_canonical_public_mark");
                        return Ok(());
                    };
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
                    let post_commands: BTreeMap<_, _> = proposal
                        .plan
                        .commands
                        .iter()
                        .filter_map(|command| match &command.action {
                            Action::Post { key, .. } => Some((key.id, command.id)),
                            _ => None,
                        })
                        .collect();
                    // Existing order quantities include fills from earlier
                    // generations/decisions. They cannot label a new action.
                    let post_only = post_commands.len() == command_ids.len();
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
                    let episode = Episode {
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
                        decision_state_sha256: controller::fingerprint(&proposal.decision.state)?,
                        frozen_proposal_sha256: controller::fingerprint(proposal)?,
                        pre_action_predictor: mm_core::learning::frozen_predictor(before)?,
                        proposal_wal_sequence: sequence,
                        proposal_sequence: after.sequence,
                        decision_ns: proposal.now_ns,
                        expires_ns: proposal.expires_ns,
                        command_ids,
                        order_ids: order_ids.into_iter().collect(),
                        post_commands,
                        prepare_ns,
                        attempts: BTreeMap::new(),
                        receipts: BTreeMap::new(),
                        receipt_candidates: BTreeMap::new(),
                        transport_hashes: BTreeMap::new(),
                        outcomes: BTreeMap::new(),
                        resolved: BTreeSet::new(),
                        accepted: false,
                        rejected: false,
                        filled_quantity: 0,
                        fills: BTreeMap::new(),
                        partial_fill: false,
                        cancel_pending: false,
                        unknown_interval: !post_only,
                        execution_cut_ns: proposal.now_ns,
                        initial_wealth_atoms: if ledger_cut_ns <= proposal.now_ns
                            && before.ledger.missing_fees() == 0
                        {
                            Some(before.ledger.trading_wealth(
                                mark.price_atoms,
                                before.config.contract.money_decimals,
                            )?)
                        } else {
                            None
                        },
                    };
                    decision_scopes
                        .insert(sequence, coverage::DecisionScope::from_episode(&episode));
                    episodes.insert(episode_id, episode);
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
                            episode.execution_cut_ns = episode.execution_cut_ns.max(*now_ns);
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
                        let attempt = durable_attempt
                            .filter(|attempt| attempt.command_id == *command_id)
                            .ok_or("mature episode attempt lacks its causal dispatch boundary")?;
                        if episode.attempts.insert(*command_id, attempt).is_some() {
                            return Err("duplicate durable attempt for one command".into());
                        }
                        episode.execution_cut_ns = episode.execution_cut_ns.max(*now_ns);
                    }
                    if let Some(order_id) = after
                        .commands
                        .get(command_id)
                        .and_then(|intent| command_order(&intent.command.action))
                        && let Some(ids) = order_episodes.get(&order_id)
                    {
                        for id in ids {
                            if let Some(episode) = episodes.get_mut(id)
                                && !episode.command_ids.contains(command_id)
                            {
                                if let Some(intent) =
                                    dispatch::attempted_intent(event, before, after)
                                    && let Action::Cancel { key } | Action::Amend { key, .. } =
                                        &intent.command.action
                                    && let Some(post) = episode.post_commands.get(&key.id)
                                    && episode.attempts.contains_key(post)
                                {
                                    let scope =
                                        decision_scopes.get_mut(id).ok_or("missing P2 scope")?;
                                    scope.first_active_censor.get_or_insert(
                                        coverage::Intervention {
                                            post_command_id: *post,
                                            command_id: *command_id,
                                            order: key.clone(),
                                            wal_sequence: sequence,
                                            attempt_ns: *now_ns,
                                        },
                                    );
                                }
                                // An intervening cancel/amend (including safety
                                // commands) changes the original exposure.
                                episode.unknown_interval = true;
                                episode.execution_cut_ns = episode.execution_cut_ns.max(*now_ns);
                            }
                        }
                    }
                }
                Event::TransportResponse {
                    command_id,
                    payload,
                } => {
                    if let Some(episode) = command_episode
                        .get(command_id)
                        .and_then(|id| episodes.get_mut(id))
                        && episode.attempts.contains_key(command_id)
                    {
                        episode
                            .transport_hashes
                            .insert(*command_id, crate::hash(payload));
                    }
                }
                Event::Timeout { command_id } => {
                    if let Some(episode) = command_episode
                        .get(command_id)
                        .and_then(|id| episodes.get_mut(id))
                    {
                        episode.unknown_interval = true;
                        episode.execution_cut_ns = episode.execution_cut_ns.max(after.clock_ns);
                    }
                }
                Event::Restart | Event::ClockDiscontinuity { .. } => {
                    official_mark = None;
                    live_binding = false;
                    private_ws_epoch = None;
                    ledger_cut_ns = 0;
                    // A later mark cannot mature an earlier receive-clock
                    // horizon. Keep the original observations in the WAL.
                    if !episodes.is_empty() {
                        *refused
                            .entry("maturity_crosses_clock_discontinuity".into())
                            .or_default() += episodes.len() as u64;
                        episodes.clear();
                        command_episode.clear();
                        order_episodes.clear();
                    }
                }
                _ => {}
            }
            let frame = evidence_frame(event).filter(|frame| {
                before.source_sequences.get(&frame.source)
                    != after.source_sequences.get(&frame.source)
            });
            let evidence_ns = frame.map_or(after.clock_ns, |frame| frame.receive_ns);
            let frame_is_live = match frame {
                Some(frame) => live_frame_binding(before, frame)?,
                None => false,
            };
            let source = frame
                .filter(|_| frame_is_live)
                .and_then(|frame| private_fill_source(&frame.source));
            let transport_gap = frame.is_some_and(|frame| {
                // All event types on this socket share an epoch. Readiness
                // and heartbeats are not themselves discontinuities, and a
                // REST reconciliation source has its own provenance.
                let ws = source == Some(PrivateFillSource::Notification)
                    || frame.source.strip_prefix("private/").is_some_and(|name| {
                        name == "transport"
                            || crate::private::BINANCE_RECORDED_EVENTS.contains(&name)
                    });
                frame_is_live && ws && {
                    let changed = private_ws_epoch
                        .replace(frame.epoch)
                        .is_some_and(|epoch| epoch != frame.epoch);
                    changed || frame.source == "private/listenKeyExpired"
                }
            });
            let private_gap = matches!(event, Event::Trip { reason } | Event::TripReduce { reason }
                if matches!(reason.as_str(), "private_connection_lost" | "private_stream_gap"
                    | "private_sequence_unanchored" | "private_snapshot_missing"
                    | "private_evidence_invalid"));
            if transport_gap || private_gap {
                for episode in episodes.values_mut() {
                    episode.unknown_interval = true;
                }
            }
            if matches!(event, Event::OfficialMark(_)) {
                official_mark = None;
                live_binding = false;
            }
            let mut fills = Vec::new();
            let mut receipts = Vec::new();
            let mut marks = Vec::new();
            let mut cash_changed = false;
            if let Some(frame) = frame {
                if !frame_is_live
                    && frame.facts.iter().any(|fact| {
                        matches!(
                            fact,
                            Fact::Fill { .. } | Fact::Receipt(_) | Fact::OrderTerminal { .. }
                        )
                    })
                {
                    for episode in episodes.values_mut() {
                        episode.unknown_interval = true;
                    }
                }
                for fact in &frame.facts {
                    if source == Some(PrivateFillSource::Reconciliation)
                        && let Fact::OrderTerminal { order, .. } = fact
                        && let Some(ids) = order_episodes.get(&order.id)
                    {
                        for id in ids {
                            if let Some(episode) = episodes.get_mut(id) {
                                // A terminal snapshot settles current state,
                                // not the at-risk path or notification coverage.
                                episode.unknown_interval = true;
                                episode.execution_cut_ns =
                                    episode.execution_cut_ns.max(evidence_ns);
                            }
                        }
                    }
                    match fact {
                        Fact::Fill { order_id, trade } => fills.push((*order_id, trade.id)),
                        Fact::Cash { id, .. } => {
                            cash_changed |=
                                before.ledger.recorded_cash(id) != after.ledger.recorded_cash(id);
                        }
                        Fact::Receipt(receipt)
                        | Fact::OrderTerminal {
                            receipt: Some(receipt),
                            ..
                        } if frame_is_live
                            && source.is_some()
                            && receipt.evidence == frame.evidence_hash =>
                        {
                            // Query availability is not a private notification time.
                            let receive = (source == Some(PrivateFillSource::Notification))
                                .then_some(frame.receive_ns);
                            receipts.push((receipt, receive));
                        }
                        Fact::OfficialMark(mark)
                            if after
                                .official_mark
                                .as_ref()
                                .is_some_and(|current| same_mark(mark, current)) =>
                        {
                            if frame_is_live
                                && official_mark_frame(frame)
                                && mark.receive_ns == frame.receive_ns
                            {
                                live_binding = true;
                                marks.push(mark);
                            } else {
                                official_mark = None;
                                live_binding = false;
                                count(&mut refused, "mark_without_official_public_source");
                            }
                        }
                        _ => {}
                    }
                }
            } else {
                match event {
                    Event::Fill { order_id, trade } => fills.push((*order_id, trade.id)),
                    Event::Cash { id, .. } => {
                        cash_changed =
                            before.ledger.recorded_cash(id) != after.ledger.recorded_cash(id);
                    }
                    Event::Receipt(receipt)
                        if command_episode
                            .get(&receipt.command_id)
                            .and_then(|id| episodes.get(id))
                            .and_then(|episode| {
                                episode.transport_hashes.get(&receipt.command_id)
                            })
                            == Some(&receipt.evidence) =>
                    {
                        receipts.push((receipt, None))
                    }
                    _ => {}
                }
            }
            if cash_changed {
                ledger_cut_ns = ledger_cut_ns.max(evidence_ns);
            }
            for (receipt, receive_ns) in receipts {
                if let Some(episode) = command_episode
                    .get(&receipt.command_id)
                    .and_then(|id| episodes.get_mut(id))
                {
                    if let Some(attempt) = episode.attempts.get(&receipt.command_id) {
                        if frame.is_some_and(|frame| frame.receive_ns < attempt.attempt_ns) {
                            episode.unknown_interval = true;
                            count(&mut refused, "receipt_predates_causal_attempt");
                            continue;
                        }
                        if source == Some(PrivateFillSource::Reconciliation) {
                            episode.unknown_interval = true;
                            episode.execution_cut_ns = episode.execution_cut_ns.max(evidence_ns);
                        }
                        let candidates = episode
                            .receipt_candidates
                            .entry(receipt.command_id)
                            .or_default();
                        if let Some(candidate) = candidates
                            .iter_mut()
                            .find(|candidate| &candidate.0 == receipt)
                        {
                            candidate.1 = candidate.1.or(receive_ns);
                        } else {
                            candidates.push((receipt.clone(), receive_ns));
                        }
                    }
                }
            }
            // Terminal receipts can be deferred until individual trades are
            // booked. Resolve only a source-witnessed canonical receipt.
            for episode in episodes.values_mut() {
                let matched: Vec<_> = episode
                    .receipt_candidates
                    .iter()
                    .filter_map(|(command_id, candidates)| {
                        let canonical = after.commands.get(command_id)?.receipt.as_ref()?;
                        let (receipt, receive_ns) = candidates
                            .iter()
                            .find(|(candidate, _)| candidate == canonical)?;
                        Some((*command_id, receipt.outcome, *receive_ns))
                    })
                    .collect();
                for (command_id, outcome, receive_ns) in matched {
                    episode.receipt_candidates.remove(&command_id);
                    episode.resolved.insert(command_id);
                    episode.execution_cut_ns = episode.execution_cut_ns.max(evidence_ns);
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
                ledger_cut_ns = ledger_cut_ns.max(evidence_ns);
                let Some(ids) = order_episodes.get(&order_id) else {
                    continue;
                };
                let first = before.ledger.recorded_trade(trade_id).is_none();
                for id in ids {
                    if let Some(episode) = episodes.get_mut(id) {
                        episode.execution_cut_ns = episode.execution_cut_ns.max(evidence_ns);
                        episode.unknown_interval |= source.is_none()
                            || (first && source == Some(PrivateFillSource::Reconciliation));
                    }
                }
                let (Some(frame), Some(_)) = (frame, source) else {
                    count(&mut refused, "fill_or_fee_without_private_source");
                    continue;
                };
                // One Fill may attach only to the decision that durably
                // attempted the original Post. No assignment to an amendment,
                // a prepared-only order, or a later decision using the order.
                let Some(episode) = ids
                    .iter()
                    .find_map(|id| {
                        episodes
                            .get(id)
                            .filter(|episode| {
                                episode
                                    .post_commands
                                    .get(&order_id)
                                    .and_then(|command| episode.attempts.get(command))
                                    .is_some_and(|attempt| attempt.attempt_ns <= frame.receive_ns)
                            })
                            .map(|_| *id)
                    })
                    .and_then(|id| episodes.get_mut(&id))
                else {
                    count(&mut refused, "fill_without_causal_post_attempt");
                    for id in ids {
                        if let Some(episode) = episodes.get_mut(id) {
                            episode.unknown_interval = true;
                        }
                    }
                    continue;
                };
                if record_fill(
                    &mut episode.fills,
                    &mut episode.filled_quantity,
                    trade,
                    first,
                    (frame.receive_ns, &frame.source, &frame.evidence_hash),
                    FillBooking {
                        post_command_id: episode.post_commands[&order_id],
                        order_id,
                        wal_sequence: sequence,
                        original_exposure_known: !episode.unknown_interval,
                    },
                )? {
                    episode.partial_fill |= after.orders.get(&order_id).is_some_and(|order| {
                        order.order.filled > 0 && order.order.filled < order.order.total
                    });
                }
            }
            if !before.orders.ptr_eq(&after.orders) {
                for episode in episodes.values_mut() {
                    observe_orders(episode, before, after, evidence_ns);
                }
            }

            for mark in marks {
                official_mark = Some(mark.clone());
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
                    if episode.execution_cut_ns > mark.receive_ns {
                        // The chosen mark has already arrived by the time of
                        // some included evidence. Do not silently shift the
                        // endpoint later to obtain a complete-looking label.
                        count(&mut refused, "maturity_mark_precedes_execution_evidence");
                        continue;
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
                    let censoring = if completely_filled && episode.filled_quantity > 0 {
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
                    let first_attempt_ns = episode
                        .attempts
                        .values()
                        .map(|attempt| attempt.attempt_ns)
                        .min();
                    let last_receipt_ns = episode.receipts.values().copied().max();
                    let notification_latency_ns = if episode.receipts.len()
                        == episode.command_ids.len()
                        && episode.command_ids.iter().all(|id| {
                            match (episode.attempts.get(id), episode.receipts.get(id)) {
                                (Some(attempt), Some(receipt)) => *receipt >= attempt.attempt_ns,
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
                        proposal_wal_sequence: episode.proposal_wal_sequence,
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
                        attempts: episode.attempts.into_values().collect(),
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
                        net_wealth_atoms: if identified
                            && ledger_cut_ns <= mark.receive_ns
                            && after.ledger.missing_fees() == 0
                        {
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
        };
        match position {
            None => Engine::inspect_history_through_bookmarks(
                wal,
                maximum_record_bytes,
                cut,
                chain_hash,
                &mut wal_position,
                &mut record,
            )?,
            Some((state, sequence, hash)) => {
                let (state, head) = Engine::inspect_history_after_bookmarks(
                    wal,
                    maximum_record_bytes,
                    std::sync::Arc::unwrap_or_clone(state),
                    (sequence, hash),
                    cut,
                    &mut wal_position,
                    &mut record,
                )?;
                if head != chain_hash {
                    return Err("causal history cut belongs to a different Core WAL chain".into());
                }
                state
            }
        }
    };
    *progress = ExportProgress {
        decision_scopes,
        dispatch,
        settled_cycles,
        episodes,
        command_episode,
        order_episodes,
        observations,
        refused,
        official_mark,
        live_binding,
        private_ws_epoch,
        ledger_cut_ns,
        wal_position,
        position: Some((std::sync::Arc::new(final_state), cut, chain_hash, maturity_ns)),
    };
    progress.position.as_ref().map(|v| v.0.as_ref()).ok_or_else(|| "missing export position".into())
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
                    fill.source.as_deref().and_then(private_fill_source)
                        != Some(PrivateFillSource::Notification)
                        || fill
                            .receive_ns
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
/// The post-Attempt next-observation forecasts are retained separately from
/// these maturity endpoint labels. Their horizons and observation measures are
/// not interchangeable; a future risk certificate remains a separate contract.
pub fn score(
    dataset: &Dataset,
    holdout_fraction: f64,
    plan: &QualificationPlan,
) -> Result<Vec<Score>> {
    score_with_coverage(dataset, holdout_fraction, plan).map(|(scores, _)| scores)
}

pub(crate) fn score_with_coverage(
    dataset: &Dataset,
    holdout_fraction: f64,
    plan: &QualificationPlan,
) -> Result<(Vec<Score>, coverage::Report)> {
    score_release(dataset, holdout_fraction, plan).map(|(scores, coverage, _)| (scores, coverage))
}

pub(crate) fn score_release(
    dataset: &Dataset,
    holdout_fraction: f64,
    plan: &QualificationPlan,
) -> Result<(Vec<Score>, coverage::Report, Vec<paired_coverage::Group>)> {
    if !(0.0 < holdout_fraction && holdout_fraction < 1.0)
        || plan.minimum_train_samples == 0
        || plan.minimum_holdout_samples == 0
        || plan.maximum_tail_loss_atoms < 0
        || plan.valid_from_ns >= plan.valid_until_ns
        || plan.maximum_evidence_age_ns == 0
    {
        return Err("invalid action qualification scoring contract".into());
    }
    let groups = validated_groups(dataset)?;
    let coverage = coverage::checked(dataset)?;
    let paired = paired_coverage::summarize(dataset, plan)?;
    let paired_actions: BTreeSet<_> = paired.iter().map(|group| {
        let candidate = group.key.candidate.as_str();
        let action = candidate.split_once("@review:").map_or(candidate, |(base, _)| base);
        (group.key.artifact_sha256.as_str(), group.key.mode, action)
    }).collect();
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
        let mut reasons = vec![if paired_actions.contains(&(source_artifact_sha256.as_str(), mode, action_id.as_str())) {
            "frozen fixed-T wealth coverage is available for audit; causal calibration and a future loss bound remain Unknown"
        } else {
            "frozen fixed-T wealth coverage is missing; action economics and future loss bound are Unknown"
        }.to_string()];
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
    Ok((scores, coverage, paired))
}

// Shared structural checks for release scoring and the frozen coverage interface.
type ObservationGroups<'a> =
    BTreeMap<(String, usize, String, String, String), Vec<&'a Observation>>;
fn validated_groups(dataset: &Dataset) -> Result<ObservationGroups<'_>> {
    if !matches!(dataset.format.as_str(), FORMAT | coverage::LEGACY)
        || dataset.maturity_ns == 0
        || mm_core::journal::parse_hex(&dataset.wal_sha256).is_none()
    {
        return Err("invalid frozen action evidence header".into());
    }
    let mut groups: BTreeMap<(String, usize, String, String, String), Vec<&Observation>> =
        BTreeMap::new();
    // The input JSON is not a WAL proof. These checks only police its
    // internal diagnostic contract; no supplied record can yield a certificate.
    let mut dispatch = BTreeMap::new();
    for row in &dataset.dispatch {
        row.validate(dataset.last_wal_sequence, dataset.last_sequence)?;
        if dispatch
            .insert((row.decision.wal_sequence, row.command.id), row)
            .is_some()
        {
            return Err("duplicate dispatch evidence for one command".into());
        }
    }
    let mut identities = BTreeSet::new();
    let mut fill_ids = BTreeSet::new();
    for observation in &dataset.observations {
        if observation.proposal_wal_sequence == 0
            || observation.proposal_wal_sequence > dataset.last_wal_sequence
            || observation.proposal_sequence == 0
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
        let min_attempt = observation
            .attempts
            .iter()
            .map(|attempt| attempt.attempt_ns)
            .min();
        let mut attempt_commands = BTreeSet::new();
        let mut attempt_wal_sequences = BTreeSet::new();
        let mut attempt_core_sequences = BTreeSet::new();
        if observation.attempts.len() as u64 != observation.attempted_commands
            || observation.first_attempt_ns != min_attempt
        {
            return Err("action evidence attempt summary differs from its command rows".into());
        }
        for attempt in &observation.attempts {
            if !observation.command_ids.contains(&attempt.command_id)
                || !attempt_commands.insert(attempt.command_id)
                || !attempt_wal_sequences.insert(attempt.wal_sequence)
                || !attempt_core_sequences.insert(attempt.core_sequence)
                || attempt.wal_sequence <= observation.proposal_wal_sequence
                || attempt.wal_sequence > dataset.last_wal_sequence
                || attempt.core_sequence <= observation.proposal_sequence
                || attempt.core_sequence > dataset.last_sequence
                || attempt.attempt_ns < observation.decision_ns
                || attempt.attempt_ns >= observation.expires_ns
                || attempt.attempt_ns > observation.mature_ns
                || observation
                    .prepare_ns
                    .is_some_and(|time| time > attempt.attempt_ns)
            {
                return Err("invalid causal action attempt boundary".into());
            }
            let dispatch = dispatch
                .get(&(observation.proposal_wal_sequence, attempt.command_id))
                .ok_or("mature attempt lacks its dispatch evidence")?;
            if dispatch.outcome != dispatch::Outcome::DurableAttempt
                || dispatch.proposal_sha256 != observation.frozen_proposal_sha256
                || dispatch.artifact_sha256 != observation.source_artifact_sha256
                || dispatch.decision.core_sequence != observation.proposal_sequence
                || dispatch.decision.clock_ns != observation.decision_ns
                || dispatch.expires_ns > observation.expires_ns
                || dispatch.endpoint.wal_sequence != attempt.wal_sequence
                || dispatch.endpoint.core_sequence != attempt.core_sequence
                || dispatch.endpoint.clock_ns != attempt.attempt_ns
            {
                return Err("mature attempt disagrees with its causal dispatch record".into());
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
        let mut actual_quantity = 0i64;
        let mut actual_fee = 0i128;
        let mut actual_fee_residual = 0i128;
        let mut missing_fee = 0u64;
        for fill in &observation.fills {
            if !fill_ids.insert(fill.trade.id)
                || fill.trade.quantity <= 0
                || fill.trade.price <= 0
                || ![-1, 1].contains(&fill.trade.side)
                || fill.receive_ns.is_none_or(|ns| {
                    observation
                        .first_attempt_ns
                        .is_none_or(|attempt| ns < attempt)
                        || ns < observation.decision_ns
                        || ns > observation.mature_ns
                })
                || fill
                    .source
                    .as_deref()
                    .and_then(private_fill_source)
                    .is_none()
                || fill
                    .evidence_hash
                    .as_deref()
                    .is_none_or(|h| mm_core::journal::parse_hex(h).is_none())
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
            || observation
                .prepare_ns
                .is_some_and(|ns| ns < observation.decision_ns || ns > observation.mature_ns)
            || (observation.attempted_commands == 0) != observation.first_attempt_ns.is_none()
            || observation.first_attempt_ns.is_some_and(|ns| {
                ns < observation.decision_ns
                    || ns > observation.mature_ns
                    || observation.prepare_ns.is_some_and(|prepare| ns < prepare)
            })
            || observation.last_receipt_ns.is_some_and(|ns| {
                observation
                    .first_attempt_ns
                    .is_none_or(|attempt| ns < attempt)
                    || ns > observation.mature_ns
            })
            || observation.notification_latency_ns.is_some_and(|latency| {
                !observation.commands_resolved
                    || observation.attempted_commands != observation.command_ids.len() as u64
                    || observation
                        .last_receipt_ns
                        .zip(observation.first_attempt_ns)
                        .and_then(|(end, start)| end.checked_sub(start))
                        != Some(latency)
            })
            || observation.net_wealth_atoms.is_some()
                && (!observation.commands_resolved
                    || observation.unknown_interval
                    || observation.missing_fee_fills != 0
                    || observation.attempted_commands != observation.command_ids.len() as u64)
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
    Ok(groups)
}
