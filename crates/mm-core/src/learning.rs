//! Own-order learning evidence (final design §6.3, §9.2, §15.5): for every
//! decision and every submitted order, the records a later prediction-
//! before-outcome evaluation needs — the decision-time state and frozen
//! proposal (model/posterior/value identity, chosen action, candidate
//! values, readiness), each command's lifecycle, every fill with its fee,
//! and the official mark at fixed horizons after each fill (markouts).
//! Derived from committed events only, kept outside the kernel state (no
//! WAL growth) and drained by the connector into its own durable store,
//! separate from the 60 s debug ring and the recovery WAL.
use crate::{
    engine::{Event, State},
    input::Fact,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Horizons (s) of the official-mark maturity after a fill.
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];
/// A capacity breach is explicit evidence loss and freezes new risk.
pub const MAX_PENDING_MARKOUTS: usize = 65_536;

/// A fill waiting for its markouts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingMarkout {
    pub order_id: u64,
    pub trade_id: u64,
    pub side: i64,
    pub price: i64,
    pub filled_ns: u64,
    /// Horizons not yet matured.
    pub remaining: Vec<u64>,
}

/// Whether replaying a duplicate mark under the former derivation would
/// have emitted or invalidated a pending horizon.
pub(crate) fn duplicate_mark_changes_labels(
    pending: &[PendingMarkout],
    mark: &crate::facts::OfficialMark,
) -> bool {
    pending.iter().any(|entry| {
        entry.remaining.iter().any(|horizon| {
            horizon
                .checked_mul(1_000_000_000)
                .and_then(|delay| entry.filled_ns.checked_add(delay))
                .is_none_or(|due| mark.receive_ns >= due)
        })
    })
}

/// The records of one committed event (`before` → `after`).
/// `records` with the canonical WAL sequence of the committed event on each
/// prediction record. `seq` is the Core state sequence, which advances
/// several times inside one WAL record (nested facts), so only `wal_seq` can
/// be compared with a durable WAL watermark.
pub fn records_at(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
    wal_sequence: u64,
) -> Vec<Value> {
    records_remembering(before, event, after, pending, wal_sequence, None)
}
/// The predictor of the state one transition left behind. The next
/// transition starts from that same state, so its prior predictor is this
/// one: the writer that owns both keeps it instead of deriving it again.
#[derive(Debug, Default)]
pub struct PredictorMemo(Option<(Option<FrozenPredictor>, Option<String>)>);
/// [`records_at`] for the single writer. `memo` must hold the predictor of
/// exactly `before` (or nothing) and is left holding the one of `after`.
pub fn records_remembering(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
    wal_sequence: u64,
    memo: Option<&mut PredictorMemo>,
) -> Vec<Value> {
    let mut out = records_with(before, event, after, pending, memo);
    for record in &mut out {
        if record["kind"]
            .as_str()
            .is_some_and(|kind| kind.starts_with("prediction_"))
            && let Some(object) = record.as_object_mut()
        {
            object.insert("wal_seq".into(), json!(wal_sequence));
        }
    }
    out
}
pub fn records(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
) -> Vec<Value> {
    records_with(before, event, after, pending, None)
}
fn records_with(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
    memo: Option<&mut PredictorMemo>,
) -> Vec<Value> {
    let mut out = Vec::new();
    let seq = after.sequence;
    let clock = after.clock_ns;
    match event {
        Event::Restart | Event::ClockDiscontinuity { .. } => {
            let reason = match event {
                Event::Restart => "restart_without_certified_physical_time_and_market_continuity",
                _ => "physical_clock_discontinuity",
            };
            for p in pending.drain(..) {
                for horizon in p.remaining {
                    out.push(json!({
                        "kind": "markout_unavailable", "seq": seq,
                        "order_id": p.order_id, "trade_id": p.trade_id,
                        "horizon_s": horizon, "filled_ns": p.filled_ns,
                        "reason": reason,
                    }));
                }
            }
        }
        Event::ContinuousDecision {
            proposal,
            delivered,
        } => out.push(json!({
            "kind": "decision",
            "seq": seq,
            "clock_ns": clock,
            // Frozen before any outcome: the whole proposal (artifact and
            // version identity, choice, values, advantage, readiness).
            "proposal": proposal,
            "delivered": delivered,
            "belief": after.continuous_state,
            "model_time": after.continuous_time,
        })),
        Event::ContinuousAssessment {
            proposal,
            delivered,
        } => out.push(json!({
            "kind": "assessment",
            "seq": seq,
            "clock_ns": clock,
            "proposal": proposal,
            "delivered": delivered,
        })),
        Event::Fill { order_id, trade } => {
            fill_records(before, after, *order_id, trade.id, None, pending, &mut out)
        }
        Event::Cash { id, .. } => cash_record(before, after, id, None, &mut out),
        Event::OfficialMark(mark) => markout_records(seq, mark, pending, &mut out),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if before.source_sequences.get(&frame.source)
                != after.source_sequences.get(&frame.source) =>
        {
            let mut seen_trades = std::collections::BTreeSet::new();
            let mut seen_cash = std::collections::BTreeSet::new();
            for fact in &frame.facts {
                match fact {
                    Fact::Fill { order_id, trade } if seen_trades.insert(trade.id) => {
                        fill_records(
                            before,
                            after,
                            *order_id,
                            trade.id,
                            Some(frame.receive_ns),
                            pending,
                            &mut out,
                        );
                    }
                    Fact::Cash { id, .. } if seen_cash.insert(id) => {
                        cash_record(before, after, id, Some(frame.receive_ns), &mut out);
                    }
                    Fact::OfficialMark(mark) => markout_records(seq, mark, pending, &mut out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    // Command lifecycle: every status change (prepared, attempted, unknown,
    // confirmed, rejected, expired...), with the command itself once.
    // Persistent maps: unchanged ones are skipped without a scan.
    let commands_changed = !before.commands.ptr_eq(&after.commands);
    let orders_changed = !before.orders.ptr_eq(&after.orders);
    for (id, intent) in after.commands.iter().filter(|_| commands_changed) {
        let old = before.commands.get(id);
        if old.is_none_or(|o| o.status != intent.status) {
            out.push(json!({
                "kind": "command",
                "seq": seq,
                "clock_ns": clock,
                "command_id": id,
                "status": intent.status,
                "command": if old.is_none() { Some(&intent.command) } else { None },
            }));
        }
    }
    // Order lifecycle: fills, terminal state, cancel races.
    for (id, order) in after.orders.iter().filter(|_| orders_changed) {
        let old = before.orders.get(id);
        let same = old.is_some_and(|o| {
            serde_json::to_value(&o.order).ok() == serde_json::to_value(&order.order).ok()
        });
        if !same {
            out.push(json!({
                "kind": "order",
                "seq": seq,
                "clock_ns": clock,
                "order_id": id,
                "order": order,
            }));
        }
    }
    if let Event::ContinuousDecision { proposal, .. } = event {
        match selected_action_predictor(after, proposal) {
            Ok(Some(predictor)) => out.push(json!({
                "kind": "selected_action_prediction_frozen", "schema": 1,
                "seq": seq, "clock_ns": clock, "predictor": predictor,
            })),
            Ok(None) => out.push(json!({
                "kind": "selected_action_prediction_unavailable", "schema": 1,
                "seq": seq, "reason": "selected_joint_predictor_unavailable",
            })),
            Err(reason) => out.push(json!({
                "kind": "learning_gap", "seq": seq,
                "reason": format!("selected_action_prediction_failed: {reason}"),
            })),
        }
    }
    prediction_records(before, event, after, &mut out, memo);
    out
}

/// The immutable function scored prospectively is the installed joint filter,
/// including its received-feature likelihood, at this already committed prior.
/// This is a density under the model's own observation measure, not a finite
/// categorical forecast, a continuous-time error bound, or trading permission.
pub const PREDICTION_SEMANTICS: &str = "joint_received_path_log_density_v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FrozenPredictor {
    pub schema: u32,
    pub semantics: String,
    pub artifact_sha256: String,
    pub model_version: String,
    #[serde(deserialize_with = "present_option")]
    pub value_sha256: Option<String>,
    pub terminal_time: f64,
    pub terminal_contract_sha256: String,
    pub flow_id: String,
    pub posterior: crate::joint::belief_qvi::JointPosterior,
    pub information: crate::joint::qvi::State,
    pub risk_resources: Vec<f64>,
    pub resource_state_sha256: String,
    pub account_state_sha256: String,
    pub execution_state_sha256: String,
    pub observation_state_sha256: String,
    pub source_state_sha256: String,
    pub authorization_sha256: String,
    #[serde(deserialize_with = "present_option")]
    pub proposal_sha256: Option<String>,
    #[serde(deserialize_with = "present_option")]
    pub adapter_binding: Option<String>,
    /// Nonprobabilistic canonical context is recoverable from the retained WAL
    /// at the enclosing record's sequence. Its hashes are identities, not an
    /// independent replacement for that account/market history.
    pub canonical_context: String,
    #[serde(deserialize_with = "present_option")]
    pub numerical_error: Option<f64>,
}
fn present_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}
impl FrozenPredictor {
    pub fn sha256(&self) -> crate::Result<String> {
        crate::joint::controller::fingerprint(self)
    }
    pub fn validate(&self) -> crate::Result<()> {
        let hash = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        if self.schema != 1
            || self.semantics != PREDICTION_SEMANTICS
            || self.canonical_context != "retained_core_wal_at_record_sequence"
            || self.flow_id.is_empty()
            || !self.posterior.time.is_finite()
            || !self.terminal_time.is_finite()
            || self.posterior.branches.is_empty()
            || self.risk_resources.iter().any(|x| !x.is_finite())
            || self.numerical_error.is_some()
            || [
                &self.artifact_sha256,
                &self.model_version,
                &self.terminal_contract_sha256,
                &self.resource_state_sha256,
                &self.account_state_sha256,
                &self.execution_state_sha256,
                &self.observation_state_sha256,
                &self.source_state_sha256,
                &self.authorization_sha256,
            ]
            .iter()
            .any(|s| !hash(s))
            || self.value_sha256.as_ref().is_some_and(|s| !hash(s))
            || self.proposal_sha256.as_ref().is_some_and(|s| !hash(s))
        {
            return Err("invalid prospective joint predictor identity or semantics".into());
        }
        Ok(())
    }
}

/// Identity of the shared configuration, derived once per instance: it is
/// the same object for every event until the contract is replaced.
fn config_sha256(config: &std::sync::Arc<crate::engine::Config>) -> crate::Result<String> {
    thread_local! {
        static KNOWN: std::cell::RefCell<Option<(std::sync::Arc<crate::engine::Config>, String)>> =
            const { std::cell::RefCell::new(None) };
    }
    KNOWN.with(|known| {
        let mut known = known.borrow_mut();
        if let Some((held, hash)) = known.as_ref()
            && std::sync::Arc::ptr_eq(held, config)
        {
            return Ok(hash.clone());
        }
        let hash = crate::joint::controller::fingerprint(&**config)?;
        *known = Some((config.clone(), hash.clone()));
        Ok(hash)
    })
}
/// Capture the installed predictor at this canonical state. Offline consumers
/// must obtain the state from the retained Core history before the outcome;
/// this identity alone does not prove action-conditional component support.
pub fn frozen_predictor(state: &State) -> crate::Result<Option<FrozenPredictor>> {
    use crate::joint::controller::fingerprint;
    if state.model_unavailable.is_some()
        || state.model_fault.is_some()
        || state.check_joint_support_for_control().is_err()
    {
        return Ok(None);
    }
    let (Some(artifact), Some(posterior), Some(information), Some(flow)) = (
        state.continuous.as_ref(),
        state.continuous_joint.as_ref(),
        state.continuous_state.as_ref(),
        state.continuous_flow.as_ref(),
    ) else {
        return Ok(None);
    };
    let runtime = &artifact.joint;
    let (artifact_sha256, model_version) = artifact.identity()?;
    let config_sha256 = config_sha256(&state.config)?;
    let frozen = FrozenPredictor {
        schema: 1,
        semantics: PREDICTION_SEMANTICS.into(),
        artifact_sha256,
        model_version,
        // Public statistical learning remains possible without a qualified
        // continuation. An absent value identity is explicit and grants none.
        value_sha256: artifact.value_hash().ok(),
        terminal_time: runtime.options.end,
        terminal_contract_sha256: fingerprint(&(
            artifact.time_origin_ns,
            artifact.expires_ns,
            runtime.options.end,
            &runtime.exit,
            &artifact.contract_hash,
        ))?,
        flow_id: flow.clone(),
        posterior: posterior.clone(),
        information: information.clone(),
        risk_resources: state.continuous_resources.clone(),
        resource_state_sha256: fingerprint(&(
            &state.continuous_resources,
            &state.residual_ledger,
            state.position_since_ns,
            state.exposure_atom_ns,
            &state.requests,
        ))?,
        account_state_sha256: fingerprint(&(
            state.ledger.position,
            state.ledger.cash_product_atoms,
            state.ledger.fee_residual(),
            state.ledger.capital_flow(),
            state.ledger.missing_fees(),
            &state.health,
            state.position_confirmed,
            &config_sha256,
        ))?,
        execution_state_sha256: fingerprint(&(&state.orders, &state.commands, &state.venue_sweep))?,
        observation_state_sha256: fingerprint(&(
            // The book by its header and the content digests of its sides.
            (
                &state.book.units,
                state.book.maximum_levels,
                state.book.epoch,
                state.book.sequence,
                state.book.receive_ns,
                state.book.bids.len(),
                state.book.bids.digest(),
                state.book.asks.len(),
                state.book.asks.digest(),
                &state.book.coverage,
                &state.book.invalid,
            ),
            &state.official_mark,
            &state.reference_price,
            &state.last_public_trade,
            &state.last_ticker,
            &state.funding_forecast,
            &state.system_health,
        ))?,
        source_state_sha256: fingerprint(&(
            &state.source_epochs,
            &state.source_sequences,
            &state.source_receive_ns,
            crate::input::PublicCursor::identities(&state.public_sources),
            state.continuous_sources.as_ref().map(|filtered| {
                (
                    filtered.core_sequence,
                    &filtered.source_sequences,
                    crate::input::PublicCursor::identities(&filtered.public_sources),
                )
            }),
        ))?,
        authorization_sha256: fingerprint(&(
            &config_sha256,
            &state.safety,
            &state.halted,
            &state.reduce_halts,
            &state.authority_sources,
            &state.authority_faults,
        ))?,
        proposal_sha256: state
            .last_continuous
            .as_ref()
            .map(fingerprint)
            .transpose()?,
        adapter_binding: state.adapter_binding.clone(),
        canonical_context: "retained_core_wal_at_record_sequence".into(),
        numerical_error: None,
    };
    frozen.validate()?;
    Ok(Some(frozen))
}

/// A probability function frozen after the selected command bundle is prepared,
/// before any subsequent exchange observation. Preparing an intent is known;
/// venue effectiveness, fills and notifications remain latent in this posterior.
/// No integration is performed on the event-processing path.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedActionPredictor {
    pub schema: u32,
    pub proposal_sha256: String,
    pub core_sequence: u64,
    pub plan: crate::joint::control::Plan,
    pub predictor: FrozenPredictor,
    pub review_time: f64,
    pub semantics: String,
}

pub fn selected_action_predictor(
    after: &State,
    proposal: &crate::joint::qvi_runtime::Proposal,
) -> crate::Result<Option<SelectedActionPredictor>> {
    use crate::joint::controller::fingerprint;
    if proposal.engine_sequence.checked_add(1) != Some(after.sequence)
        || after
            .last_continuous
            .as_ref()
            .map(fingerprint)
            .transpose()?
            != Some(fingerprint(proposal)?)
    {
        return Err("selected-action predictor requires its committed decision state".into());
    }
    let Some(predictor) = frozen_predictor(after)? else {
        return Ok(None);
    };
    if predictor.artifact_sha256 != proposal.artifact_hash
        || predictor.posterior.time != proposal.decision.time
        || !proposal.decision.next_review.is_finite()
        || proposal.decision.next_review <= predictor.posterior.time
        || proposal.decision.next_review > predictor.terminal_time
    {
        return Err("selected-action predictor has inconsistent model, time or review".into());
    }
    proposal.plan.validate()?;
    Ok(Some(SelectedActionPredictor {
        schema: 1,
        proposal_sha256: fingerprint(proposal)?,
        core_sequence: after.sequence,
        plan: proposal.plan.clone(),
        predictor,
        review_time: proposal.decision.next_review,
        semantics:
            "selected_prepared_action_until_next_observation_review_or_local_command_change_v1"
                .into(),
    }))
}

/// Numerical joint distribution under the frozen selected action. Physical
/// order quantities, latent partial fills, receipt/censoring state, prices,
/// wealth and path risk remain in each posterior branch together; no product
/// of separately fitted marginals is introduced. These are model predictions,
/// never exchange fills or ledger facts, and not a terminal-g wealth forecast.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionForecastOutcome {
    pub probability: f64,
    pub duration: f64,
    pub expected_incremental_wealth: f64,
    pub posterior: crate::joint::belief_qvi::JointPosterior,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SelectedActionForecast {
    pub frozen: SelectedActionPredictor,
    pub outcomes: Vec<ActionForecastOutcome>,
    /// Conditional QVI error for this selected action and continuation class.
    /// This is separate from the filtering `JointOperatorError` persisted in
    /// `LikelihoodRecord` and remains unknown when no local proof exists.
    pub local_error: Option<f64>,
    pub coverage: String,
}

/// Expand only in the non-hot evidence consumer using the exact decision
/// snapshot reconstructed from committed Core history. The future observations
/// are not inputs. A fresh artifact or later state cannot be substituted.
pub fn expand_selected_action(
    after: &State,
    proposal: &crate::joint::qvi_runtime::Proposal,
) -> crate::Result<Option<SelectedActionForecast>> {
    use crate::joint::qvi::SparseInformationModel;
    let Some(frozen) = selected_action_predictor(after, proposal)? else {
        return Ok(None);
    };
    let artifact = after
        .continuous
        .as_ref()
        .ok_or("selected-action artifact absent")?;
    let runtime = &artifact.joint;
    let mut kernel = artifact.joint_kernel(runtime);
    let prior = &frozen.predictor.posterior;
    let duration = frozen.review_time - prior.time;
    kernel.maximum_review_seconds = duration;
    kernel.validate_state(prior.time, prior)?;
    let action = kernel.selected_action(prior.time, duration, prior, &frozen.predictor.flow_id)?;
    if action.outcomes.is_empty() || action.outcomes.len() > runtime.law.maximum_observations {
        return Err("selected-action forecast lacks bounded exhaustive outcomes".into());
    }
    let mut probability = 0.0;
    let mut outcomes = Vec::new();
    outcomes
        .try_reserve_exact(action.outcomes.len())
        .map_err(|_| "forecast allocation failed")?;
    for outcome in action.outcomes {
        if !outcome.probability.is_finite()
            || outcome.probability <= 0.0
            || !outcome.duration.is_finite()
            || outcome.duration <= 0.0
            || outcome.duration > duration
            || !outcome.reward.is_finite()
        {
            return Err("invalid selected-action probability, duration or reward".into());
        }
        probability += outcome.probability;
        outcomes.push(ActionForecastOutcome {
            probability: outcome.probability,
            duration: outcome.duration,
            expected_incremental_wealth: outcome.reward,
            posterior: outcome.state,
        });
    }
    if !probability.is_finite() || (probability - 1.0).abs() > 1e-9 {
        return Err("selected-action predictive distribution lost probability".into());
    }
    Ok(Some(SelectedActionForecast {
        frozen, outcomes, local_error: action.local_error,
        coverage: "Numerical next-observation/review law conditional on no intervening local command transition; any actual Attempt/activation/control change invalidates this forecast. No continuous-observation matching certificate, future policy, terminal-g, statistical or economic qualification".into(),
    }))
}

/// Do not extract another probability model from the outcomes. The only score
/// is the one the installed K actually added to the canonical filter. These
/// records are called after the event was appended to Core WAL; model, prior,
/// observation and score can therefore be recovered from that same lineage.
fn prediction_records(
    before: &State,
    event: &Event,
    after: &State,
    out: &mut Vec<Value>,
    mut memo: Option<&mut PredictorMemo>,
) {
    let remembered = memo.as_mut().and_then(|memo| memo.0.take());
    let mut left = None;
    let result = (|| -> crate::Result<()> {
        use crate::joint::{belief_qvi::JointObservation, controller::fingerprint};
        let (prior, prior_hash) = match remembered {
            Some(known) => known,
            None => {
                let prior = frozen_predictor(before)?;
                let hash = prior.as_ref().map(FrozenPredictor::sha256).transpose()?;
                (prior, hash)
            }
        };
        let next = frozen_predictor(after)?;
        let next_hash = next.as_ref().map(FrozenPredictor::sha256).transpose()?;
        left = Some((next.clone(), next_hash.clone()));
        let artifact_changed = match (&before.continuous, &after.continuous) {
            (Some(a), Some(b)) => !std::sync::Arc::ptr_eq(a, b),
            (None, Some(_)) => true,
            _ => false,
        };
        // The whole artifact is recorded once, when it is installed or
        // replaced. A predictor that becomes available again on the same
        // artifact names it by `artifact_sha256`; re-serializing megabytes
        // of model on every reactivation stalled the ingest loop.
        if artifact_changed && let Some(artifact) = &after.continuous {
            let (identity, version) = artifact.identity()?;
            out.push(json!({"kind":"prediction_model", "schema":1,
                "seq":after.sequence, "artifact_sha256":identity,
                "model_version":version, "artifact":artifact}));
        }
        let observation = match event {
            Event::EvidenceApplied {
                frame,
                joint: Some(joint),
                ..
            } => Some((joint.as_ref(), Some(frame.as_ref()))),
            Event::JointEvidence { observation, .. } => Some((observation.as_ref(), None)),
            _ => None,
        };
        if let Some((observation, raw_frame)) = observation {
            let batches_before = before
                .continuous_likelihood
                .as_ref()
                .map_or(0, |r| r.batches);
            let duplicate_identity = prior.as_ref().is_some_and(|p| {
                observation
                    .observation
                    .identity()
                    .is_some_and(|id| p.posterior.consumed.iter().any(|old| old == id))
                    || matches!(observation.observation, JointObservation::NoMessage { .. })
                        && before.continuous.as_ref().is_some_and(|artifact| {
                            artifact
                                .model_time(observation.observation.receive_ns())
                                .is_ok_and(|time| time <= p.posterior.time)
                        })
            });
            let duplicate = duplicate_identity
                || match &prior {
                    Some(p) => crate::joint::belief_qvi::private_notification_consumed(
                        &p.posterior,
                        &observation.observation,
                    )?,
                    None => false,
                };
            let score = after.continuous_likelihood.as_ref().filter(|score| {
                !duplicate
                    && score.support_projection.is_none()
                    && next.is_some()
                    && batches_before.checked_add(1) == Some(score.batches)
                    && score.flow_id == observation.flow_id
                    && after
                        .continuous_joint
                        .as_ref()
                        .is_some_and(|p| p.time == score.time)
            });
            let kind = match &observation.observation {
                JointObservation::Public { .. } => "public_arrival",
                JointObservation::Private { .. } => "private_notification",
                JointObservation::Other { .. } => "other_arrival",
                JointObservation::NoMessage { .. } => "covered_no_message",
                JointObservation::Side { .. } => "received_side_evidence",
                JointObservation::Reconciliation { .. } => "exogenous_reconciliation",
            };
            if let (Some(prior), Some(prior_hash), Some(score)) = (&prior, &prior_hash, score) {
                out.push(json!({"kind":"prediction_scored", "schema":1,
                    "seq":after.sequence, "before_sequence":before.sequence,
                    "clock_ns":after.clock_ns, "predictor_sha256":prior_hash,
                    "semantics":PREDICTION_SEMANTICS, "observation_kind":kind,
                    "selected_proposal_sha256":prior.proposal_sha256,
                    "active_flow_id":prior.flow_id,
                    "execution_state_sha256":prior.execution_state_sha256,
                    "observation_sha256":fingerprint(&(observation, raw_frame))?,
                    "observation":observation, "canonical_frame":raw_frame,
                    "from_model_time":prior.posterior.time, "to_model_time":score.time,
                    "batches_before":batches_before, "batches_after":score.batches,
                    "cumulative_before":before.continuous_likelihood.as_ref().map_or(0.0,|r|r.cumulative),
                    "log_likelihood":score.log_likelihood, "cumulative_after":score.cumulative,
                    "posterior_sha256":fingerprint(&after.continuous_joint)?,
                    "numerical_error":null, "baseline_log_likelihood":null,
                    "component_qualification":"Unknown", "economic_qualification":"Unknown"}));
            } else {
                out.push(json!({"kind":"prediction_unscored", "schema":1,
                    "seq":after.sequence, "before_sequence":before.sequence,
                    "observation_sha256":fingerprint(&(observation, raw_frame))?,
                    "observation_kind":kind, "predictor_sha256":prior_hash,
                    "batches_before":batches_before,
                    "batches_after":after.continuous_likelihood.as_ref().map(|r|r.batches),
                    "support_projection": after.continuous_likelihood.as_ref().and_then(|record| record.support_projection),
                    "reason":after.model_unavailable.as_deref().or(after.model_fault.as_deref())
                        .or_else(|| after.continuous_likelihood.as_ref()
                            .and_then(|record| record.support_projection)
                            .map(|_| crate::joint::belief_qvi::projection::UNQUALIFIED))
                        .unwrap_or(if duplicate { "duplicate_or_empty_observation_not_another_sample" } else { "prior_unavailable_or_no_unique_likelihood_increment" })}));
            }
        }
        if prior_hash != next_hash {
            if let (Some(predictor), Some(hash)) = (next, next_hash) {
                out.push(json!({"kind":"prediction_frozen", "schema":1,
                    "seq":after.sequence, "clock_ns":after.clock_ns,
                    "predictor_sha256":hash, "predictor":predictor}));
            } else if prior.is_some() {
                out.push(json!({"kind":"prediction_invalidated", "schema":1,
                    "seq":after.sequence,"predictor_sha256":prior_hash,
                    "reason":after.model_unavailable.as_deref().or(after.model_fault.as_deref())
                        .unwrap_or("joint_predictor_no_longer_active")}));
            }
        }
        Ok(())
    })();
    if let Err(reason) = result {
        out.push(json!({"kind":"learning_gap", "seq":after.sequence,
            "reason":format!("prospective_prediction_record_failed: {reason}")}));
    }
    // A failed derivation leaves nothing remembered: the next transition
    // derives its prior itself.
    if let Some(memo) = memo {
        memo.0 = left;
    }
}

/// Compare authoritative ledger identities, including late fee completion.
/// A standalone Core fill has no receive timestamp in its event. Its Core
/// clock is retained for audit, but cannot establish a physical markout label.
fn fill_records(
    before: &State,
    after: &State,
    order_id: u64,
    trade_id: u64,
    receive_ns: Option<u64>,
    pending: &mut Vec<PendingMarkout>,
    out: &mut Vec<Value>,
) {
    let Some(confirmed) = after.ledger.recorded_trade(trade_id) else {
        return;
    };
    let previous = before.ledger.recorded_trade(trade_id);
    if previous == Some(confirmed) {
        return;
    }
    out.push(json!({
        "kind": if previous.is_none() { "fill" } else { "fill_fee" },
        "seq": after.sequence,
        "receive_ns": receive_ns.unwrap_or(after.clock_ns),
        "receive_time_basis": if receive_ns.is_some() { "canonical_frame_receive_ns" }
            else { "unknown_event_time_core_clock_for_audit_only" },
        "order_id": order_id,
        "trade": confirmed,
        "order": after.orders.get(&order_id),
    }));
    if previous.is_some() {
        return;
    }
    let Some(filled_ns) = receive_ns else {
        for horizon in MARKOUT_HORIZONS_S {
            out.push(json!({
                "kind": "markout_unavailable", "seq": after.sequence,
                "order_id": order_id, "trade_id": trade_id,
                "horizon_s": horizon, "filled_ns": after.clock_ns,
                "reason": "fill_receive_time_unavailable",
            }));
        }
        return;
    };
    if pending.len() >= MAX_PENDING_MARKOUTS {
        out.push(json!({
            "kind": "learning_gap", "seq": after.sequence,
            "trade_id": trade_id, "reason": "pending_markout_capacity_exceeded",
        }));
        return;
    }
    pending.push(PendingMarkout {
        order_id,
        trade_id,
        side: confirmed.side,
        price: confirmed.price,
        filled_ns,
        remaining: MARKOUT_HORIZONS_S.to_vec(),
    });
}

fn cash_record(
    before: &State,
    after: &State,
    id: &str,
    receive_ns: Option<u64>,
    out: &mut Vec<Value>,
) {
    let Some((delta, residual, capital)) = after.ledger.recorded_cash(id) else {
        return;
    };
    if before.ledger.recorded_cash(id).is_some() {
        return;
    }
    out.push(json!({
        "kind": "cash", "seq": after.sequence, "id": id,
        "receive_ns": receive_ns.unwrap_or(after.clock_ns),
        "receive_time_basis": if receive_ns.is_some() { "canonical_frame_receive_ns" }
            else { "unknown_event_time_core_clock_for_audit_only" },
        "delta": delta, "residual": residual, "capital": capital,
    }));
}

fn markout_records(
    seq: u64,
    mark: &crate::facts::OfficialMark,
    pending: &mut Vec<PendingMarkout>,
    out: &mut Vec<Value>,
) {
    for p in pending.iter_mut() {
        p.remaining.retain(|h| {
            let Some(due) = h
                .checked_mul(1_000_000_000)
                .and_then(|delay| p.filled_ns.checked_add(delay))
            else {
                out.push(json!({
                    "kind": "markout_unavailable", "seq": seq,
                    "order_id": p.order_id, "trade_id": p.trade_id,
                    "horizon_s": h, "filled_ns": p.filled_ns,
                    "reason": "markout_clock_overflow",
                }));
                return false;
            };
            if mark.receive_ns < due {
                return true;
            }
            out.push(json!({
                "kind": "markout", "seq": seq,
                "order_id": p.order_id, "trade_id": p.trade_id,
                "horizon_s": h, "due_ns": due,
                "observation_delay_ns": mark.receive_ns - due,
                "sampling": "first_observed_mark_at_or_after_horizon",
                "mark_receive_ns": mark.receive_ns, "mark_price_atoms": mark.price_atoms,
                "fill_price": p.price, "side": p.side,
            }));
            false
        });
    }
    pending.retain(|p| !p.remaining.is_empty());
}
