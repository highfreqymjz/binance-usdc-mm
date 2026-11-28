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
    joint::belief_qvi::joint_wealth,
};
use imbl::ordmap::DiffItem;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// Horizons (s) of the official-mark maturity after a fill.
pub const MARKOUT_HORIZONS_S: [u64; 4] = [1, 10, 60, 300];
/// A capacity breach is explicit evidence loss and freezes new risk.
pub const MAX_PENDING_MARKOUTS: usize = 65_536;

/// A fill waiting for its markouts.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingMarkout {
    pub order_id: u64,
    pub trade_id: u64,
    pub side: i64,
    pub price: i64,
    /// Receive time of the fill's private notification: the latest the fill
    /// can have happened, and the instant every horizon is counted from.
    pub filled_ns: u64,
    /// Earliest the fill can have happened on the same clock, from the
    /// exchange's own transaction time and the verified clock-offset bounds.
    /// None: the notification's arrival is all that is known of the instant.
    pub filled_lower_ns: Option<u64>,
    /// Horizons not yet matured.
    pub remaining: Vec<u64>,
}

/// Where the exchange's transaction time of a fill lies on the local receive
/// clock: its earliest instant, given the verified bounds of the exchange
/// clock's offset to the local wall clock. The notification's receive time
/// is the upper end. Without a current clock proof, or with an exchange time
/// that would follow the receipt, nothing is claimed.
pub fn fill_instant_lower(
    state: &State,
    exchange_time_ns: Option<u64>,
    receive_ns: u64,
) -> Option<u64> {
    const ENDPOINT: &str = "/fapi/v1/time";
    if state.authority_faults.contains_key(ENDPOINT) {
        return None;
    }
    let proof = state.authority_sources.get(ENDPOINT)?;
    if receive_ns < proof.receive_ns || proof.valid_until_ns.is_none_or(|until| receive_ns >= until) {
        return None;
    }
    // offset = exchange clock − local wall clock, within [lower, upper] ms.
    let (_, upper_ms) = proof.clock_offset_ms?;
    let wall_anchor = i128::from(proof.wall_time_ns?);
    let receive_anchor = i128::from(proof.receive_ns);
    // Local wall time of the transaction is at least exchange − upper offset;
    // the exchange stamp is the start of its millisecond.
    let wall = i128::from(exchange_time_ns?) - i128::from(upper_ms) * 1_000_000;
    let lower = u64::try_from(receive_anchor + (wall - wall_anchor)).ok()?;
    (lower <= receive_ns).then_some(lower)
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

/// The predictor of the state one transition left behind. The next
/// transition starts from that same state, so its prior predictor is this
/// one: the writer that owns both keeps it instead of deriving it again.
#[derive(Debug, Default)]
pub struct PredictorMemo(Option<(Option<FrozenPredictor>, Option<String>)>);
/// The records of one committed event. Prediction records carry its WAL
/// sequence because the Core state sequence can advance within one event.
/// The memo holds the predictor of `before` or is empty, and is updated to `after`.
pub fn records_remembering(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
    wal_sequence: u64,
    memo: &mut PredictorMemo,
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
fn records_with(
    before: &State,
    event: &Event,
    after: &State,
    pending: &mut Vec<PendingMarkout>,
    memo: &mut PredictorMemo,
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
            fill_records(before, after, *order_id, trade.id, None, false, pending, &mut out)
        }
        Event::Cash { id, .. } => cash_record(before, after, id, None, None, &mut out),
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
                            matches!(frame.source.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE"),
                            pending,
                            &mut out,
                        );
                    }
                    Fact::Cash { id, reported_income_ms, .. } if seen_cash.insert(id) => {
                        cash_record(
                            before,
                            after,
                            id,
                            Some(frame.receive_ns),
                            *reported_income_ms,
                            &mut out,
                        );
                    }
                    Fact::OfficialMark(mark) => markout_records(seq, mark, pending, &mut out),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    // The persistent-map diff skips shared subtrees. Keep the learning
    // stream keyed to status changes and emit the command body on creation.
    for change in before.commands.diff(&after.commands) {
        let (id, intent, command) = match change {
            DiffItem::Add(id, intent) => (id, intent, Some(&intent.command)),
            DiffItem::Update { old: (_, old), new: (id, intent) }
                if old.status != intent.status => (id, intent, None),
            _ => continue,
        };
        out.push(json!({
            "kind": "command",
            "seq": seq,
            "clock_ns": clock,
            "command_id": id,
            "status": intent.status,
            "command": command,
        }));
    }
    // Order records track changes to the order itself. A change confined to
    // managed metadata does not produce a lifecycle record.
    for change in before.orders.diff(&after.orders) {
        let (id, order) = match change {
            DiffItem::Add(id, order) => (id, order),
            DiffItem::Update { old: (_, old), new: (id, order) }
                if old.order != order.order => (id, order),
            _ => continue,
        };
        out.push(json!({
            "kind": "order",
            "seq": seq,
            "clock_ns": clock,
            "order_id": id,
            "order": order,
        }));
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
    freeze_with_execution_identity(state, None)
}

fn freeze_with_execution_identity(
    state: &State,
    execution_identity: Option<&str>,
) -> crate::Result<Option<FrozenPredictor>> {
    if state.model_unavailable.is_some()
        || state.model_fault.is_some()
        || state.check_exact_joint_support().is_err()
    {
        return Ok(None);
    }
    snapshot_predictor(state, execution_identity)
}

fn snapshot_predictor(
    state: &State,
    execution_identity: Option<&str>,
) -> crate::Result<Option<FrozenPredictor>> {
    use crate::joint::controller::fingerprint;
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
        terminal_contract_sha256: artifact.terminal_contract_identity()?,
        flow_id: flow.clone(),
        posterior: posterior.clone(),
        information: information.clone(),
        risk_resources: state.continuous_resources.clone(),
        resource_state_sha256: fingerprint(&(
            &state.continuous_resources,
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
        execution_state_sha256: match execution_identity {
            Some(identity) => identity.to_owned(),
            None => fingerprint(&(&state.orders, &state.commands, &state.venue_sweep))?,
        },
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observation: Option<crate::joint::qvi::FirstArrivalObservation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub integration_start: Option<f64>,
    pub expected_incremental_wealth: f64,
    pub posterior: crate::joint::belief_qvi::JointPosterior,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptedReceiptProbability {
    pub bound: crate::joint::belief_qvi::ForwardReceiptProbability,
    /// Absolute error bound for the represented boundary's event mass.
    pub nominal_error_upper: f64,
}

impl AttemptedReceiptProbability {
    fn nominal_error(
        bound: &crate::joint::belief_qvi::ForwardReceiptProbability,
        outcomes: &[ActionForecastOutcome],
    ) -> crate::Result<f64> {
        use crate::joint::qvi::{FirstArrivalObservation, cell_enclosure::Interval};
        let mut receipt = Interval::point(0.0);
        let mut total = Interval::point(0.0);
        for outcome in outcomes {
            let observation = outcome.observation.as_ref()
                .ok_or("durable-attempt observation is missing")?;
            let probability = Interval::point(outcome.probability);
            total = total.add(probability)?;
            if observation.label != FirstArrivalObservation::SILENT {
                receipt = receipt.add(probability)?;
            }
        }
        let difference = bound.probability.sub(receipt.div_positive(total)?)?;
        Ok(difference.lower.abs().max(difference.upper.abs()).min(1.0))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttemptedActionForecast {
    pub predictor: FrozenPredictor,
    pub time_origin_ns: u64,
    pub joint_kernel_version: String,
    pub input_operator_error: crate::joint::belief_qvi::JointOperatorError,
    pub input_support_projection: Option<crate::joint::belief_qvi::JointSupportProjection>,
    pub review_time: f64,
    pub outcomes: Vec<ActionForecastOutcome>,
    pub first_arrival_numerical_error: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_arrival_projection: Option<crate::joint::qvi::FirstArrivalProjection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub any_receipt_by_review: Option<AttemptedReceiptProbability>,
    /// Zero when the complete stopped row matches the deterministic timer.
    /// Kept in exported Attempt evidence for its existing readers.
    pub local_error: Option<f64>,
    pub coverage: String,
}

impl AttemptedActionForecast {
    pub fn validate(&self, attempt_ns: u64, command_id: u64) -> crate::Result<()> {
        use crate::joint::belief_qvi::{JointCommandIdentity, model_time};
        use crate::joint::{controller::fingerprint, qvi::cell_enclosure::Interval};
        self.predictor.validate()?;
        self.input_operator_error.validate()?;
        if let Some(projection) = self.input_support_projection {
            projection.validate()?;
        }
        let prior = &self.predictor.posterior;
        if self.coverage.is_empty()
            || self.joint_kernel_version.is_empty()
            || self.input_operator_error.kernel_version.as_deref()
                != Some(self.joint_kernel_version.as_str())
            || prior.time != model_time(self.time_origin_ns, attempt_ns)?
            || !prior.known_commands.iter().any(|command| {
                command.identity == JointCommandIdentity::Canonical(command_id)
            })
            || !self.review_time.is_finite()
            || self.review_time <= prior.time
            || self.review_time > self.predictor.terminal_time
            || self.outcomes.is_empty()
            || [self.local_error, self.first_arrival_numerical_error]
                .into_iter()
                .flatten()
                .any(|error| !error.is_finite() || error < 0.0)
        {
            return Err("invalid durable-attempt forecast boundary or error record".into());
        }
        if let Some(projection) = self.first_arrival_projection
            && (self.first_arrival_numerical_error != Some(projection.l1_upper()?)
                || self.local_error.is_some())
        {
            return Err("durable-attempt projection components differ from their L1 bound".into());
        }
        let duration = self.review_time - prior.time;
        let mut probability = 0.0;
        for outcome in &self.outcomes {
            if !outcome.probability.is_finite()
                || outcome.probability <= 0.0
                || !outcome.duration.is_finite()
                || outcome.duration <= 0.0
                || outcome.duration > duration
                || !outcome.expected_incremental_wealth.is_finite()
                || !outcome.posterior.time.is_finite()
                || outcome.posterior.time <= prior.time
                || outcome.posterior.time > self.review_time
                || outcome.integration_start.is_some_and(|start| {
                    !start.is_finite() || start < prior.time || start >= outcome.posterior.time
                        || outcome.observation.as_ref().is_none_or(|observation| {
                            observation.label == crate::joint::qvi::FirstArrivalObservation::SILENT
                        })
                })
            {
                return Err("invalid durable-attempt forecast outcome".into());
            }
            probability += outcome.probability;
        }
        if !probability.is_finite() || (probability - 1.0).abs() > 1e-9 {
            return Err("durable-attempt predictive distribution lost probability".into());
        }
        if let Some(receipt) = &self.any_receipt_by_review {
            let clock = &receipt.bound;
            clock.validate()?;
            let elapsed = Interval::point(self.review_time).sub(Interval::point(prior.time))?;
            if clock.prior_fingerprint != fingerprint(prior)?
                || clock.flow != self.predictor.flow_id
                || clock.origin_seconds != prior.time
                || clock.duration_seconds != elapsed
                || receipt.nominal_error_upper != AttemptedReceiptProbability::nominal_error(clock, &self.outcomes)?
            {
                return Err("durable-attempt receipt bound differs from its forecast boundary".into());
            }
        }
        Ok(())
    }
}

/// Forecast from the exact post-Attempt boundary during offline WAL replay.
/// A different decision, stale filter watermark, or an attempt at/after the
/// selected review has no forecast under this conditioning contract.
pub fn expand_attempted_action(
    before: &State,
    after: &State,
    command_id: u64,
    attempt_ns: u64,
    proposal_sha256: &str,
) -> crate::Result<Option<AttemptedActionForecast>> {
    use crate::{
        engine::CommandStatus,
        joint::belief_qvi::JointCommandIdentity,
    };
    let (Some(prior_command), Some(attempted), Some(proposal)) = (
        before.commands.get(&command_id),
        after.commands.get(&command_id),
        after.last_continuous.as_ref(),
    ) else {
        return Ok(None);
    };
    if before.sequence.checked_add(1) != Some(after.sequence)
        || after.clock_ns != attempt_ns
        || prior_command.status != CommandStatus::Prepared
        || attempted.status != CommandStatus::Attempted
        || attempted.attempted_ns != Some(attempt_ns)
        || !proposal
            .plan
            .commands
            .iter()
            .any(|command| command.id == command_id)
        || crate::joint::controller::fingerprint(proposal)? != proposal_sha256
    {
        return Ok(None);
    }
    if after.check_model_available().is_err()
        || after
            .continuous_sources
            .as_ref()
            .is_none_or(|sources| sources.core_sequence != after.sequence)
    {
        return Ok(None);
    }
    let (Some(predictor), Some(artifact), Some(likelihood)) = (
        snapshot_predictor(after, None)?,
        after.continuous.as_ref(),
        after.continuous_likelihood.as_ref(),
    ) else {
        return Ok(None);
    };
    let runtime = &artifact.joint;
    let prior = &predictor.posterior;
    let review_time = proposal.decision.next_review;
    let joint_kernel_version = artifact.current_joint_kernel_version()?;
    if predictor.artifact_sha256 != proposal.artifact_hash
        || predictor.proposal_sha256.as_deref() != Some(proposal_sha256)
        || prior.time != artifact.model_time(attempt_ns)?
        || likelihood.time != prior.time
        || likelihood.flow_id != predictor.flow_id
        || likelihood.operator_error.kernel_version.as_deref() != Some(joint_kernel_version.as_str())
        || !review_time.is_finite()
        || review_time <= prior.time
        || review_time > predictor.terminal_time
    {
        return Ok(None);
    }
    let Some(index) = prior.known_commands.iter().position(|command| {
        command.identity == JointCommandIdentity::Canonical(command_id)
    }) else {
        return Ok(None);
    };
    let Some(model_command) = runtime
        .law
        .catalog
        .get(prior.known_mode)
        .and_then(|mode| mode.commands.get(index))
    else {
        return Ok(None);
    };
    if model_command.status != CommandStatus::Attempted {
        return Ok(None);
    }
    let kernel = artifact.joint_kernel(runtime);
    let duration = review_time - prior.time;
    kernel.validate_state(prior.time, prior)?;
    let action = kernel.selected_review(prior.time, duration, prior, &predictor.flow_id, duration)?;
    if action.outcomes.len() > runtime.law.maximum_observations {
        return Err("durable-attempt forecast exceeds the released observation capacity".into());
    }
    use crate::joint::qvi::cell_enclosure::Interval;
    let elapsed = Interval::point(review_time).sub(Interval::point(prior.time))?;
    let receipt_bound = kernel.forward_receipt_probability(prior, &predictor.flow_id, elapsed).ok();
    let prior_wealth = joint_wealth(prior);
    let outcomes: Vec<_> = action
        .outcomes
        .into_iter()
        .map(|outcome| ActionForecastOutcome {
            probability: outcome.probability,
            duration: outcome.duration,
            observation: Some(outcome.observation),
            integration_start: outcome.integration_start,
            expected_incremental_wealth: joint_wealth(&outcome.state) - prior_wealth,
            posterior: outcome.state,
        })
        .collect();
    let any_receipt_by_review = receipt_bound.map(|bound| {
        let nominal_error_upper = AttemptedReceiptProbability::nominal_error(&bound, &outcomes)?;
        Ok::<_, String>(AttemptedReceiptProbability { bound, nominal_error_upper })
    }).transpose()?;
    let forecast = AttemptedActionForecast {
        predictor,
        time_origin_ns: artifact.time_origin_ns,
        joint_kernel_version,
        input_operator_error: likelihood.operator_error.clone(),
        input_support_projection: likelihood.support_projection,
        review_time,
        outcomes,
        first_arrival_numerical_error: action.first_arrival_law.numerical_error(),
        first_arrival_projection: action.projection,
        any_receipt_by_review,
        local_error: action.first_arrival_law.numerically_exact().then_some(0.0),
        coverage: "Numerical next-observation/review law from the durable Attempt, conditional on no intervening local command or control change".into(),
    };
    forecast.validate(attempt_ns, command_id)?;
    Ok(Some(forecast))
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
    memo: &mut PredictorMemo,
) {
    let remembered = memo.0.take();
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
        let execution_identity = prior.as_ref()
            .filter(|_| before.orders.ptr_eq(&after.orders)
                && before.commands.ptr_eq(&after.commands)
                && before.venue_sweep == after.venue_sweep)
            .map(|predictor| predictor.execution_state_sha256.as_str());
        let next = freeze_with_execution_identity(after, execution_identity)?;
        let next_hash = next.as_ref().map(FrozenPredictor::sha256).transpose()?;
        let (next, next_hash) = left.insert((next, next_hash));
        let artifact_changed = match (&before.continuous, &after.continuous) {
            (Some(a), Some(b)) => !std::sync::Arc::ptr_eq(a, b),
            (None, Some(_)) => true,
            _ => false,
        };
        // The whole artifact is recorded once, when it is installed or
        // replaced. A predictor that becomes available again on the same
        // artifact names it by `artifact_sha256`; re-serializing megabytes
        // of model on every reactivation stalled the ingest loop.
        // It is recorded in its embedded encoding (`Artifact::to_wire_value`),
        // the text the installation record already carries.
        if artifact_changed && let Some(artifact) = &after.continuous {
            let (identity, version) = artifact.identity()?;
            out.push(json!({"kind":"prediction_model", "schema":1,
                "seq":after.sequence, "artifact_sha256":identity,
                "model_version":version, "artifact":artifact.to_wire_value()?}));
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
                JointObservation::SettledFunding { .. } => {
                    "funding_settlement"
                }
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
        if prior_hash.as_ref() != next_hash.as_ref() {
            if let (Some(predictor), Some(hash)) = (next.as_ref(), next_hash.as_ref()) {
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
    memo.0 = left;
}

/// Compare authoritative ledger identities, including late metadata completion.
/// A standalone Core fill has no receive timestamp in its event. Its Core
/// clock is retained for audit, but cannot establish a physical markout label.
fn fill_records(
    before: &State,
    after: &State,
    order_id: u64,
    trade_id: u64,
    receive_ns: Option<u64>,
    notification: bool,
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
    // The fill's physical instant is an interval on the receive clock: it
    // ends at the notification's arrival, and starts at the exchange's own
    // transaction time when a current clock proof places that time locally.
    // A markout counted from the arrival alone would book the notification's
    // delay as price impact; the interval states how much of it is unknown.
    let exchange_time_ns = confirmed.execution_ms.and_then(|ms| ms.checked_mul(1_000_000));
    let filled_lower_ns = receive_ns.filter(|_| notification)
        .and_then(|received| fill_instant_lower(after, exchange_time_ns, received));
    let kind = match previous {
        None => "fill",
        Some(prior) if prior.fee != confirmed.fee => "fill_fee",
        Some(_) => "fill_metadata",
    };
    out.push(json!({
        "kind": kind,
        "seq": after.sequence,
        "receive_ns": receive_ns.unwrap_or(after.clock_ns),
        "receive_time_basis": if receive_ns.is_some() { "canonical_frame_receive_ns" }
            else { "unknown_event_time_core_clock_for_audit_only" },
        "exchange_time_ns": exchange_time_ns,
        "fill_time_lower_ns": filled_lower_ns,
        "fill_time_basis": if filled_lower_ns.is_some() {
            "exchange_transaction_time_within_verified_clock_offset"
        } else {
            "notification_receive_time_upper_bound_only"
        },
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
        filled_lower_ns,
        remaining: MARKOUT_HORIZONS_S.to_vec(),
    });
}

fn cash_record(
    before: &State,
    after: &State,
    id: &str,
    receive_ns: Option<u64>,
    reported_income_ms: Option<u64>,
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
        "reported_income_ms": reported_income_ms,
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
                // The horizon is counted from the notification's arrival: the
                // true elapsed time since the fill exceeds it by at most this.
                "fill_time_lower_ns": p.filled_lower_ns,
                "horizon_excess_upper_ns": p.filled_lower_ns.map(|lower| p.filled_ns - lower),
                "mark_receive_ns": mark.receive_ns, "mark_price_atoms": mark.price_atoms,
                "fill_price": p.price, "side": p.side,
            }));
            false
        });
    }
    pending.retain(|p| !p.remaining.is_empty());
}
