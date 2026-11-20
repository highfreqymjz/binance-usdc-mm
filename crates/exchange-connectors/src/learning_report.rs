//! Read-only diagnostics of durable own-order learning evidence. Reuses the
//! Core ledger for fill/fee identity and self financing. This is the wealth
//! of the source-scoped fills, not a reconstruction of the full account,
//! funding, capital transfers or terminal liquidation. WAL replay does not
//! authenticate its inputs against the exchange.
use crate::{
    Result,
    action_evidence::{
        PrivateFillSource, evidence_frame, live_frame_binding, official_mark_frame,
        private_fill_source, same_mark,
    },
};
use mm_core::{
    engine::{CommandStatus, Event, Intent, State},
    input::Fact,
    joint::control::{Action, Command},
};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};
const MAXIMUM_REPORT_IDENTITIES: usize = 262_144;

#[derive(Clone, Copy)]
struct PrivateEvidence {
    source: PrivateFillSource,
    clock_epoch: u64,
    unmodified_post: bool,
}

struct OrderAttempt {
    receive_clock_epoch: u64,
    attempted_ns: u64,
    unmodified_post: bool,
}

struct ValuationMark {
    record_cut: u64,
    clock_epoch: u64,
    receive_ns: u64,
    price: i64,
}

#[derive(Serialize)]
struct DispatchStart {
    decision_wal_sequence: u64,
    decision_sequence: u64,
    clock_epoch: u64,
    candidate_hash: String,
    artifact_hash: String,
    decision_solution_hash: String,
    mode: usize,
    choice: mm_core::joint::qvi::Choice,
    command: Command,
    created_ns: u64,
    expires_ns: u64,
    first_prepared_ns: Option<u64>,
}

#[derive(Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum DispatchOutcome {
    DurableAttempt { request_serial: u64 },
    ExpiredUnsent,
    WithdrawnUnsent,
    AbandonedUnsent,
    CensoredAtClockBoundary,
    CensoredAtArchiveCut,
}

#[derive(Serialize)]
struct DispatchEvidence {
    #[serde(flatten)]
    start: DispatchStart,
    #[serde(flatten)]
    outcome: DispatchOutcome,
    end_wal_sequence: u64,
    elapsed_ns: u64,
}

/// Attribute execution evidence only to the durable Core transition that
/// reserved the request and moved the exact prepared command to Attempted.
fn durable_attempt<'a>(event: &Event, before: &State, after: &'a State) -> Option<&'a Intent> {
    let Event::Attempt {
        command_id, now_ns, ..
    } = event
    else {
        return None;
    };
    before.adapter_binding.as_ref()?;
    let previous = before.commands.get(command_id)?;
    let current = after.commands.get(command_id)?;
    (previous.status == CommandStatus::Prepared
        && previous.attempted_ns.is_none()
        && current.status == CommandStatus::Attempted
        && current.attempted_ns == Some(*now_ns)
        && current.request_serial.is_some())
    .then_some(current)
}

/// One observation per command in a committed decision, including the cases
/// that never reached Attempt. Only a durable Attempt counts as the event.
#[derive(Default)]
struct DecisionDispatch {
    open: BTreeMap<u64, DispatchStart>,
    evidence: Vec<DispatchEvidence>,
}

impl DecisionDispatch {
    fn record(
        &mut self,
        event: &Event,
        before: &State,
        after: &State,
        wal: u64,
        epoch: u64,
        attempt: Option<&Intent>,
    ) -> Result<()> {
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            return self.censor(wal, before.clock_ns, false);
        }
        if let Event::ContinuousDecision { proposal, .. } = event
            && before.adapter_binding.is_some()
        {
            for command in &proposal.plan.commands {
                if self.open.len() + self.evidence.len() >= MAXIMUM_REPORT_IDENTITIES {
                    return Err("learning report decision-to-attempt capacity exceeded".into());
                }
                let intent = after
                    .commands
                    .get(&command.id)
                    .ok_or("decision command missing after replay")?;
                let start = DispatchStart {
                    decision_wal_sequence: wal,
                    decision_sequence: after.sequence,
                    clock_epoch: epoch,
                    candidate_hash: proposal.readiness.candidate_hash.clone(),
                    artifact_hash: proposal.artifact_hash.clone(),
                    decision_solution_hash: proposal.joint_solution_hash.clone(),
                    mode: proposal.decision.state.mode,
                    choice: proposal.decision.choice.clone(),
                    command: intent.command.clone(),
                    created_ns: intent.created_ns,
                    expires_ns: intent.expires_ns,
                    first_prepared_ns: None,
                };
                if self.open.insert(command.id, start).is_some() {
                    return Err("duplicate command in decision dispatch history".into());
                }
            }
        }
        if before.commands.ptr_eq(&after.commands) {
            return Ok(());
        }
        let mut resolved = Vec::new();
        for (&id, start) in &mut self.open {
            let intent = after
                .commands
                .get(&id)
                .ok_or("decision command lost before dispatch disposition")?;
            if intent.status == CommandStatus::Prepared && start.first_prepared_ns.is_none() {
                start.first_prepared_ns = Some(after.clock_ns);
            }
            if let Some(attempt) = attempt.filter(|attempt| attempt.command.id == id) {
                let request_serial = attempt
                    .request_serial
                    .ok_or("durable attempt lacks request serial")?;
                let attempted_ns = attempt
                    .attempted_ns
                    .ok_or("durable attempt lacks Core time")?;
                resolved.push((
                    id,
                    DispatchOutcome::DurableAttempt { request_serial },
                    attempted_ns,
                ));
            } else if intent.status == CommandStatus::Abandoned && intent.attempted_ns.is_none() {
                let outcome = match event {
                    Event::ExpireUnsent { now_ns } if *now_ns >= start.expires_ns => {
                        DispatchOutcome::ExpiredUnsent
                    }
                    Event::WithdrawUnsent { command_id, .. } if *command_id == id => {
                        DispatchOutcome::WithdrawnUnsent
                    }
                    _ => DispatchOutcome::AbandonedUnsent,
                };
                resolved.push((id, outcome, after.clock_ns));
            }
        }
        for (id, outcome, end) in resolved {
            let start = self
                .open
                .remove(&id)
                .ok_or("decision dispatch disposition without a start")?;
            self.finish(start, outcome, wal, end)?;
        }
        Ok(())
    }

    fn censor(&mut self, wal: u64, end: u64, at_cut: bool) -> Result<()> {
        for start in std::mem::take(&mut self.open).into_values() {
            let outcome = if at_cut {
                DispatchOutcome::CensoredAtArchiveCut
            } else {
                DispatchOutcome::CensoredAtClockBoundary
            };
            self.finish(start, outcome, wal, end)?;
        }
        Ok(())
    }

    fn finish(
        &mut self,
        start: DispatchStart,
        outcome: DispatchOutcome,
        wal: u64,
        end: u64,
    ) -> Result<()> {
        let elapsed_ns = end
            .checked_sub(start.created_ns)
            .ok_or("decision dispatch crossed its clock epoch")?;
        self.evidence.push(DispatchEvidence {
            start,
            outcome,
            end_wal_sequence: wal,
            elapsed_ns,
        });
        Ok(())
    }
}

#[derive(Default)]
struct ReplaySources {
    // Record ordinal, not merely Core sequence: one event can emit several
    // records. The archive is rehashed after aggregation before any output.
    private: BTreeMap<u64, PrivateEvidence>,
    marks: BTreeMap<u64, u64>, // markout record ordinal -> clock epoch
    valuation: Option<ValuationMark>,
    decision_dispatch: DecisionDispatch,
}

/// Recompute the retained evidence through the original Core transition path
/// before reporting it. All Core WAL segments from Initialize are required;
/// a checkpoint cannot reconstruct the observations omitted by a missing part.
pub fn report(
    contract: &mm_core::contracts::Contract,
    dir: &Path,
    core_wal: &Path,
    maximum_record_bytes: usize,
) -> Result<Value> {
    let (verified, sources) = verify_core_history(contract, dir, core_wal, maximum_record_bytes)?;
    let mut report = summarize(contract, dir, Some(&sources))?;
    if report["archive_sha256"] != verified["archive_sha256"] {
        return Err("learning archive changed between Core recomputation and reporting".into());
    }
    report["decision_dispatch"] = json!({
        "scope": "Per command from a committed decision through the first durable Attempt, unsent disposition or censoring boundary. Durations use only the decision clock epoch and stop at the verified archive cut. Attempt records a durable reservation, not confirmed transport or execution.",
        "records": sources.decision_dispatch.evidence,
    });
    report["core_recomputation"] = verified;
    Ok(report)
}

fn verify_core_history(
    contract: &mm_core::contracts::Contract,
    dir: &Path,
    core_wal: &Path,
    maximum_record_bytes: usize,
) -> Result<(Value, ReplaySources)> {
    use mm_core::engine::Engine;
    if maximum_record_bytes == 0 {
        return Err("learning verification needs a positive Core record capacity".into());
    }
    contract.validate()?;
    // Freeze the complete archive's cut before replay. A batch can contain no
    // semantic records, so the next record alone cannot identify its endpoint.
    let mut frozen = crate::learning_store::RecordReader::open(dir)?;
    while frozen.next_record()?.is_some() {}
    let watermark = frozen
        .watermark()
        .cloned()
        .ok_or("learning archive lacks a durable Core batch watermark")?;
    let archive_sha256 = frozen.sha256();
    let mut archive = crate::learning_store::RecordReader::open(dir)?;
    let mut expected = archive.next_record()?;
    let mut pending = Vec::new();
    let mut checked = 0u64;
    let mut scored = 0u64;
    let mut predictions = 0u64;
    let mut sources = ReplaySources::default();
    let mut attempts = BTreeMap::<u64, OrderAttempt>::new();
    let mut clock_epoch = 0u64;
    let state = Engine::inspect_history_through(
        core_wal,
        maximum_record_bytes,
        watermark.sequence,
        mm_core::journal::parse_hex(&watermark.chain_hash)
            .ok_or("invalid learning Core chain hash")?,
        |wal_sequence, before, event, after| {
            let attempt = durable_attempt(event, before, after);
            sources.decision_dispatch.record(
                event,
                before,
                after,
                wal_sequence,
                clock_epoch,
                attempt,
            )?;
            if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
                clock_epoch = wal_sequence;
                sources.valuation = None;
            }
            if let Some(intent) = attempt {
                let attempted_ns = intent
                    .attempted_ns
                    .ok_or("durable attempt lacks Core time")?;
                let (order, unmodified_post) = match &intent.command.action {
                    Action::Post { key, .. } => (Some(key.id), true),
                    Action::Reduce { .. } => (Some(intent.command.id), false),
                    Action::Amend { key, .. } | Action::Cancel { key } => {
                        if let Some(attempt) = attempts.get_mut(&key.id) {
                            attempt.unmodified_post = false;
                        }
                        (None, false)
                    }
                };
                if let Some(order) = order {
                    attempts.entry(order).or_insert(OrderAttempt {
                        receive_clock_epoch: clock_epoch,
                        attempted_ns,
                        unmodified_post,
                    });
                    if attempts.len() > MAXIMUM_REPORT_IDENTITIES {
                        return Err("learning report attempted-order capacity exceeded".into());
                    }
                }
            }
            let frame = evidence_frame(event).filter(|frame| {
                before.source_sequences.get(&frame.source)
                    != after.source_sequences.get(&frame.source)
            });
            let mut private = None;
            let mut official_mark = None;
            if let Some(frame) = frame {
                if let Some(source) = private_fill_source(&frame.source)
                    && live_frame_binding(before, frame)?
                {
                    private = Some((frame, source));
                }
                if frame
                    .facts
                    .iter()
                    .any(|fact| matches!(fact, Fact::OfficialMark(_)))
                {
                    sources.valuation = None;
                    if official_mark_frame(frame)
                        && live_frame_binding(before, frame)?
                        && let Some(mark) = after.official_mark.as_ref()
                        && mark.receive_ns == frame.receive_ns
                        && frame.facts.iter().any(|fact| {
                            matches!(fact,
                            Fact::OfficialMark(candidate) if same_mark(candidate, mark))
                        })
                    {
                        official_mark = Some(mark);
                        sources.valuation = Some(ValuationMark {
                            record_cut: checked,
                            clock_epoch,
                            receive_ns: mark.receive_ns,
                            price: mark.price_atoms,
                        });
                    }
                }
            } else if matches!(event, Event::OfficialMark(_)) {
                sources.valuation = None;
            }
            // inspect_history applies the original State::apply_inner, including
            // apply_joint_evidence -> condition_joint_observation. The scores and
            // posterior below therefore come from executing the installed law
            // again, not from trusting any archived score or posterior hash.
            let records = mm_core::learning::records_at(before, event, after, &mut pending, wal_sequence);
            for actual in records {
                let kind = actual["kind"].as_str().unwrap_or("unknown");
                if kind == "learning_gap" {
                    return Err(format!(
                        "Core recomputation has an evidence gap at WAL record {wal_sequence}"
                    ));
                }
                let saved = expected.take().ok_or_else(|| {
                    format!("learning archive omits recomputed {kind} at WAL record {wal_sequence}")
                })?;
                if saved != actual {
                    return Err(format!(
                        "learning record differs from Core recomputation at WAL record {wal_sequence} ({kind})"
                    ));
                }
                checked += 1;
                match kind {
                    "fill" | "fill_fee" => {
                        if let Some((frame, source)) = private
                            && let Some(order) = actual["order_id"].as_u64()
                            && let Some(attempt) = attempts.get(&order)
                            && (attempt.receive_clock_epoch != clock_epoch
                                || attempt.attempted_ns <= frame.receive_ns)
                            && actual["receive_ns"].as_u64() == Some(frame.receive_ns)
                            && let Some(confirmed) = actual["trade"]["id"].as_u64()
                                .and_then(|id| after.ledger.recorded_trade(id))
                            && frame.facts.iter().any(|fact| matches!(fact,
                                Fact::Fill { order_id, trade } if *order_id == order && trade == confirmed))
                        {
                            sources.private.insert(checked, PrivateEvidence {
                                source,
                                clock_epoch,
                                // Keep the booked fill in the source-scoped KPI,
                                // not in an earlier clock epoch's decision label.
                                unmodified_post: attempt.unmodified_post
                                    && attempt.receive_clock_epoch == clock_epoch,
                            });
                        }
                    }
                    "markout" => {
                        if let Some(mark) = official_mark
                            && actual["mark_receive_ns"].as_u64() == Some(mark.receive_ns)
                            && actual["mark_price_atoms"].as_i64() == Some(mark.price_atoms)
                        {
                            sources.marks.insert(checked, clock_epoch);
                        }
                    }
                    _ => {}
                }
                if sources.private.len() > 2 * MAXIMUM_REPORT_IDENTITIES
                    || sources.marks.len() > 4 * MAXIMUM_REPORT_IDENTITIES
                {
                    return Err("learning report provenance capacity exceeded".into());
                }
                predictions += u64::from(kind.starts_with("prediction_"));
                scored += u64::from(kind == "prediction_scored");
                expected = archive.next_record()?;
            }
            if wal_sequence == watermark.sequence && expected.is_some() {
                return Err("learning archive contains records beyond its frozen Core cut".into());
            }
            Ok(())
        },
    )?;
    if expected.is_some() {
        return Err("learning archive contains records beyond its frozen Core cut".into());
    }
    sources
        .decision_dispatch
        .censor(watermark.sequence, state.clock_ns, true)?;
    if archive.sha256() != archive_sha256 || archive.watermark() != Some(&watermark) {
        return Err("learning archive changed between cut capture and Core recomputation".into());
    }
    // The report's units must describe the account whose Core chain was used.
    let actual = &state.config.contract;
    if contract.identity != actual.identity
        || serde_json::to_value(contract.units()).map_err(|e| e.to_string())?
            != serde_json::to_value(actual.units()).map_err(|e| e.to_string())?
        || contract.money_decimals != actual.money_decimals
        || contract.notional_multiplier()? != actual.notional_multiplier()?
    {
        return Err(
            "learning report contract disagrees with canonical Core identity or money units".into(),
        );
    }
    Ok((
        json!({
            "archive_sha256":archive_sha256,
            "core_wal":core_wal,
            "through":watermark,
            "canonical_history_verified":true,
            "recomputed_records":checked,
            "recomputed_prediction_records":predictions,
            "recomputed_scored_observations":scored,
            "joint_prediction_recomputation_verified":scored > 0,
            "model_qualification":"Unknown",
            "economic_qualification":"Unknown",
            "scope":"Core event replay verifies the derived records, including the joint likelihood and posterior."
        }),
        sources,
    ))
}

// The existing aggregation fixtures are deliberately archive-only. The
// public report always supplies replay provenance (even if it is empty).
#[cfg(test)]
fn summarize_archive(contract: &mm_core::contracts::Contract, dir: &Path) -> Result<Value> {
    summarize(contract, dir, None)
}

fn summarize(
    contract: &mm_core::contracts::Contract,
    dir: &Path,
    sources: Option<&ReplaySources>,
) -> Result<Value> {
    let mut archive = crate::learning_store::RecordReader::open(dir)?;
    let files = archive.file_count();
    let money = 10_f64.powi(i32::from(contract.money_decimals));
    let mut ledger = mm_core::ledger::Ledger::with_contract(contract, 0)?;
    let mut decisions: BTreeMap<u64, Value> = BTreeMap::new();
    let mut order_decision: BTreeMap<u64, u64> = BTreeMap::new();
    let mut ambiguous_orders = BTreeSet::new();
    let mut trade_decision: BTreeMap<u64, Option<u64>> = BTreeMap::new();
    // Trade -> order and optional notification clock (epoch, receive_ns).
    let mut trades: BTreeMap<u64, (u64, Option<(u64, u64)>)> = BTreeMap::new();
    let mut labels: BTreeMap<(u64, u64), Value> = BTreeMap::new();
    let mut markouts: BTreeMap<u64, (f64, u64, u64)> = BTreeMap::new();
    let mut fill_markouts: BTreeMap<(u64, u64), (f64, u64)> = BTreeMap::new();
    let mut decision_fills: BTreeMap<u64, u64> = BTreeMap::new();
    let (mut records, mut unavailable, mut gaps) = (0u64, 0u64, 0u64);
    let (mut notification_fills, mut reconciliation_fills) = (0u64, 0u64);
    let (mut excluded_fills, mut excluded_fees, mut excluded_markouts) = (0u64, 0u64, 0u64);
    let mut v_all = 0i128;
    let mut last_mark: Option<(u64, i64)> = None;
    // This is evidence arrival for valuation only, even for history rows;
    // markout horizons use the separate notification time in `trades`.
    let mut last_fill_arrival: Option<(u64, u64, u64)> = None; // record, epoch, receive_ns
    let mut predictions = PredictionReport::default();
    while let Some(r) = archive.next_record()? {
        records += 1;
        predictions.consume(&r)?;
        let seq = r["seq"].as_u64();
        match r["kind"].as_str() {
            Some("decision") => {
                let seq = seq.ok_or("learning decision sequence missing")?;
                let d = json!({
                    "value":r["proposal"]["decision"]["value"], "advantage":r["proposal"]["decision"]["advantage"],
                    "choice":r["proposal"]["decision"]["choice"], "artifact":r["proposal"]["artifact_hash"],
                });
                if decisions.get(&seq).is_some_and(|old| old != &d) {
                    return Err("conflicting learning decision identity".into());
                }
                decisions.insert(seq, d);
            }
            Some("command") => {
                let action = &r["command"]["action"];
                let post = action["Post"]["key"]["id"].as_u64();
                // A decision prepares its commands in the same committed
                // transition. A later amend/cancel cannot become the origin.
                if let Some(seq) = seq
                    && decisions.contains_key(&seq)
                {
                    if let Some(order) = post {
                        if order_decision
                            .insert(order, seq)
                            .is_some_and(|old| old != seq)
                        {
                            ambiguous_orders.insert(order);
                        }
                    } else if let Some(order) = action["Amend"]["key"]["id"]
                        .as_u64()
                        .or_else(|| action["Cancel"]["key"]["id"].as_u64())
                        && order_decision.contains_key(&order)
                    {
                        ambiguous_orders.insert(order);
                    }
                }
            }
            Some("fill") | Some("fill_fee") => {
                let fee_update = r["kind"] == "fill_fee";
                let private = sources.and_then(|sources| sources.private.get(&records));
                if sources.is_some() && private.is_none() {
                    if fee_update {
                        excluded_fees += 1;
                    } else {
                        excluded_fills += 1;
                    }
                    continue;
                }
                let trade: mm_core::ledger::Trade = serde_json::from_value(r["trade"].clone())
                    .map_err(|e| format!("invalid learning fill: {e}"))?;
                let order = r["order_id"]
                    .as_u64()
                    .ok_or("learning fill order missing")?;
                let received = r["receive_ns"]
                    .as_u64()
                    .ok_or("learning fill receive time missing")?;
                let old = trades.get(&trade.id);
                if old.is_none() && fee_update {
                    if sources.is_some() {
                        // A supported fee update cannot upgrade the source of
                        // the original execution or add it to this ledger.
                        excluded_fees += 1;
                        continue;
                    }
                    return Err("learning fee update lacks original fill evidence".into());
                }
                if old.is_some_and(|(o, _)| *o != order) {
                    return Err("learning fill changed order identity".into());
                }
                let delta = ledger.trade(trade.clone())?;
                if delta != 0 {
                    let notification_time = match private {
                        Some(evidence) if evidence.source == PrivateFillSource::Reconciliation => {
                            reconciliation_fills += 1;
                            None
                        }
                        Some(evidence) => {
                            notification_fills += 1;
                            Some((evidence.clock_epoch, received))
                        }
                        None => Some((0, received)), // archive-only fixture
                    };
                    trades.insert(trade.id, (order, notification_time));
                    let epoch = private.map_or(0, |evidence| evidence.clock_epoch);
                    let latest_receive = last_fill_arrival
                        .filter(|(_, old_epoch, _)| *old_epoch == epoch)
                        .map_or(received, |(_, _, previous)| previous.max(received));
                    last_fill_arrival = Some((records, epoch, latest_receive));
                    v_all = v_all
                        .checked_add(contract.notional(trade.price, trade.quantity)?)
                        .ok_or("learning volume overflow")?;
                    let decision = (!ambiguous_orders.contains(&order)
                        && private.is_none_or(|evidence| evidence.unmodified_post))
                    .then(|| order_decision.get(&order).copied())
                    .flatten();
                    trade_decision.insert(trade.id, decision);
                    if let Some(d) = decision {
                        *decision_fills.entry(d).or_insert(0) += 1;
                    }
                }
            }
            Some("markout") | Some("markout_unavailable") => {
                let id = r["trade_id"]
                    .as_u64()
                    .ok_or("learning label trade missing")?;
                let observed = r["kind"] == "markout";
                if let Some(sources) = sources
                    && (trades
                        .get(&id)
                        .and_then(|(_, time)| *time)
                        .is_none_or(|(epoch, _)| {
                            observed && sources.marks.get(&records) != Some(&epoch)
                        }))
                {
                    excluded_markouts += 1;
                    continue;
                }
                let h = r["horizon_s"]
                    .as_u64()
                    .ok_or("learning label horizon missing")?;
                if !mm_core::learning::MARKOUT_HORIZONS_S.contains(&h) {
                    return Err("invalid learning label horizon".into());
                }
                if let Some(old) = labels.get(&(id, h)) {
                    if old != &r {
                        return Err("conflicting learning maturity label".into());
                    }
                    continue;
                }
                labels.insert((id, h), r.clone());
                if labels.len() > 4 * MAXIMUM_REPORT_IDENTITIES {
                    return Err("learning report label capacity exceeded".into());
                }
                let &(order, notification_time) = trades
                    .get(&id)
                    .ok_or("learning markout lacks fill evidence")?;
                if r["order_id"].as_u64() != Some(order) {
                    return Err("learning label changed order identity".into());
                }
                if r["kind"] == "markout_unavailable" {
                    unavailable += 1;
                    continue;
                }
                let (_, filled_ns) =
                    notification_time.ok_or("learning markout lacks notification time")?;
                let trade = ledger
                    .recorded_trade(id)
                    .ok_or("learning markout lacks ledger trade")?;
                let mark = r["mark_price_atoms"]
                    .as_i64()
                    .ok_or("learning mark price missing")?;
                let received = r["mark_receive_ns"]
                    .as_u64()
                    .ok_or("learning mark receive time missing")?;
                let due = filled_ns
                    .checked_add(
                        h.checked_mul(1_000_000_000)
                            .ok_or("markout horizon overflow")?,
                    )
                    .ok_or("markout time overflow")?;
                if mark <= 0
                    || received < due
                    || r["side"].as_i64() != Some(trade.side)
                    || r["fill_price"].as_i64() != Some(trade.price)
                    || r["order_id"].as_u64() != Some(order)
                {
                    return Err("learning markout conflicts with its fill or time".into());
                }
                // Current labels must carry the complete timing identity.
                if r["due_ns"].as_u64() != Some(due)
                    || r["observation_delay_ns"].as_u64() != Some(received - due)
                    || r["sampling"] != "first_observed_mark_at_or_after_horizon"
                {
                    return Err("learning markout timing schema is incomplete or invalid".into());
                }
                let bp = trade.side as f64 * (mark as f64 - trade.price as f64)
                    / trade.price as f64
                    * 1e4;
                let e = markouts.entry(h).or_insert((0.0, 0, 0));
                e.0 += bp;
                e.1 += 1;
                e.2 = e.2.max(received - due);
                if let Some(Some(d)) = trade_decision.get(&id) {
                    // One trade's several horizons are correlated labels,
                    // not repeated independent samples of one target.
                    let e = fill_markouts.entry((*d, h)).or_insert((0.0, 0));
                    e.0 += bp;
                    e.1 += 1;
                }
                if last_mark.is_none_or(|(time, _)| received >= time) {
                    last_mark = Some((received, mark));
                }
            }
            Some("learning_gap") => gaps += 1,
            _ => {}
        }
        if trades.len() > MAXIMUM_REPORT_IDENTITIES
            || decisions.len() > MAXIMUM_REPORT_IDENTITIES
            || order_decision.len() > MAXIMUM_REPORT_IDENTITIES
            || labels.len() > 4 * MAXIMUM_REPORT_IDENTITIES
        {
            return Err(
                "learning report identity capacity exceeded; select a bounded evidence period"
                    .into(),
            );
        }
    }
    let mut fee_atoms = 0i128;
    let mut fee_residual = 0i128;
    for id in trades.keys() {
        let t = ledger
            .recorded_trade(*id)
            .ok_or("learning ledger identity missing")?;
        fee_atoms = fee_atoms
            .checked_add(t.fee.unwrap_or(0))
            .ok_or("learning fee overflow")?;
        fee_residual = fee_residual
            .checked_add(t.fee_residual)
            .ok_or("learning fee residual overflow")?;
    }
    let mark = match sources {
        Some(sources) => sources
            .valuation
            .as_ref()
            .filter(|mark| {
                last_fill_arrival.is_some_and(|(record, epoch, receive)| {
                    mark.record_cut >= record
                        && (mark.clock_epoch != epoch || mark.receive_ns >= receive)
                })
            })
            .map(|mark| (mark.receive_ns, mark.price)),
        None => last_mark
            .filter(|(received, _)| last_fill_arrival.is_none_or(|(_, _, last)| *received >= last)),
    };
    let evidence_incomplete = sources.is_some() && (trades.is_empty() || excluded_fills != 0);
    let net = if evidence_incomplete || ledger.missing_fees() != 0 || gaps != 0 {
        None
    } else if ledger.position == 0 {
        Some(ledger.cash_product_atoms as f64 / money - ledger.fee_residual() as f64 / 1e18)
    } else {
        mark.map(|(_, price)| {
            ledger
                .wealth(price)
                .map(|w| w as f64 / money - ledger.fee_residual() as f64 / 1e18)
        })
        .transpose()?
    };
    let volume = v_all as f64 / money;
    let scored: Vec<Value> = decisions.iter().map(|(seq, d)| {
        let n = decision_fills.get(seq).copied().unwrap_or(0);
        json!({"seq":seq,"predicted":d,"fills":n,
            "realized_markout_bp_by_horizon_s":fill_markouts.iter()
                .filter(|((decision,_),_)| decision == seq)
                .map(|((_,h),(sum,n))| (h.to_string(),json!({"mean":sum / *n as f64,"n":n})))
                .collect::<serde_json::Map<String,Value>>(),
            "outcome_status":if n == 0 {"NoSourceScopedFill; exposure/censoring unknown"} else {"SourceScopedFill; external authenticity unknown"},
            "censored":Value::Null})
    }).collect();
    Ok(json!({
        "files":files,"records":records,"archive_sha256":archive.sha256(),
        "own_fill_qualification":"Unknown",
        "own_fill_evidence":{
            "scope":"Local replay of live-bound private evidence and a prior durable order attempt; no exchange authentication",
            "notification_fills":notification_fills,"reconciliation_fills":reconciliation_fills,
            "excluded_fill_records":excluded_fills,"excluded_fee_updates":excluded_fees,
            "excluded_markout_records":excluded_markouts
        },
        "kpi":{"fills":trades.len(),"maker_share":Value::Null,
            "maker_share_status":"NotVerified: learning records lack the venue maker flag",
            "v_all":volume,"fees":if !evidence_incomplete && ledger.missing_fees()==0 {Some(fee_atoms as f64/money+fee_residual as f64/1e18)} else {None},
            "unknown_fee_fills":ledger.missing_fees(),"net_trading_wealth":net,
            "e_all_bp":if volume>0.0 {net.map(|n| 1e4*n/volume)} else {None},
            "open_position_atoms":ledger.position.to_string(),
            "net_is_marked_at_last_official_mark":ledger.position != 0 && net.is_some() && mark.is_some(),
            "valuation_receive_ns":mark.map(|(time,_)|time)},
        "markout_bp_by_horizon_s":markouts.iter().map(|(h,(sum,n,delay))| (h.to_string(),json!({"mean":sum / *n as f64,"n":n,"maximum_observation_delay_ns":delay}))).collect::<serde_json::Map<String,Value>>(),
        "markout_sampling":"first observed live public mark at/after the notification-receive horizon on the same clock epoch; no exchange execution-time or reconciliation-time markout",
        "unavailable_markouts":unavailable,"learning_gaps":gaps,
        "fills_without_unique_decision_attribution":trade_decision.values().filter(|d|d.is_none()).count(),
        "prospective_joint_predictions":predictions.finish()?,
        "model_qualification":"Unknown: recorded same-kernel prospective likelihoods require an identified observation measure, prospectively selected baseline, uncertainty and component support",
        "economic_qualification":"Unknown: diagnostic marks do not reconstruct terminal liquidatable wealth or future loss bounds",
        "horizons_are_correlated":true,
        "decisions":scored,
        "caveat":"KPIs describe only the source-scoped subset, not authenticated exchange activity or the full account. Funding, capital flows, initial inventory and liquidation are not reconstructed. Missing or excluded fill evidence, missing fees or a required current mark can withhold wealth. Decision values and markouts are not a calibrated prediction score; no observed fill does not establish right censoring.",
    }))
}
/// A bounded audit of the chronological records. It never fits a new law or
/// scores the next observation against a predictor first created afterward.
#[derive(Default)]
struct PredictionReport {
    model: Option<mm_core::joint::qvi_runtime::Artifact>,
    models: BTreeSet<String>,
    active: Option<(u64, String, mm_core::learning::FrozenPredictor)>,
    expected_posterior: Option<(u64, String)>,
    latest_sequence: u64,
    frozen: u64,
    scored: u64,
    unscored: u64,
    invalidated: u64,
    by_kind: BTreeMap<(String, String, String, String), (u64, f64)>,
    last_scored_sequence: Option<u64>,
}
fn required_u64(record: &Value, name: &str) -> Result<u64> {
    record[name]
        .as_u64()
        .ok_or_else(|| format!("prediction record missing {name}"))
}
fn required_str<'a>(record: &'a Value, name: &str) -> Result<&'a str> {
    record[name]
        .as_str()
        .ok_or_else(|| format!("prediction record missing {name}"))
}
fn required_f64(record: &Value, name: &str) -> Result<f64> {
    record[name]
        .as_f64()
        .filter(|x| x.is_finite())
        .ok_or_else(|| format!("prediction record invalid {name}"))
}
fn require_fields(record: &Value, fields: &[&str]) -> Result<()> {
    let object = record
        .as_object()
        .ok_or("prediction record is not an object")?;
    if object.len() != fields.len() || fields.iter().any(|f| !object.contains_key(*f)) {
        return Err("prediction record has missing or unknown schema fields".into());
    }
    Ok(())
}
impl PredictionReport {
    fn consume(&mut self, record: &Value) -> Result<()> {
        use mm_core::{joint::controller::fingerprint, learning::FrozenPredictor};
        let Some(kind) = record["kind"]
            .as_str()
            .filter(|k| k.starts_with("prediction_"))
        else {
            return Ok(());
        };
        let seq = required_u64(record, "seq")?;
        if record["schema"] != 1 || seq == 0 || seq < self.latest_sequence {
            return Err("prospective prediction sequence or schema invalid".into());
        }
        self.latest_sequence = seq;
        match kind {
            "prediction_model" => {
                require_fields(
                    record,
                    &[
                        "kind",
                        "schema",
                        "seq",
                        "artifact_sha256",
                        "model_version",
                        "artifact",
                    ],
                )?;
                let artifact: mm_core::joint::qvi_runtime::Artifact =
                    serde_json::from_value(record["artifact"].clone())
                        .map_err(|e| format!("invalid archived prediction model: {e}"))?;
                let (identity, version) = artifact.identity()?;
                if record["artifact_sha256"] != identity || record["model_version"] != version {
                    return Err("archived prediction model identity mismatch".into());
                }
                self.models.insert(identity);
                if self.models.len() > MAXIMUM_REPORT_IDENTITIES {
                    return Err("prediction model identity capacity exceeded".into());
                }
                self.model = Some(artifact);
            }
            "prediction_frozen" => {
                require_fields(
                    record,
                    &[
                        "kind",
                        "schema",
                        "seq",
                        "clock_ns",
                        "predictor_sha256",
                        "predictor",
                    ],
                )?;
                let predictor: FrozenPredictor =
                    serde_json::from_value(record["predictor"].clone())
                        .map_err(|e| format!("invalid frozen prediction: {e}"))?;
                predictor.validate()?;
                let hash = predictor.sha256()?;
                if record["predictor_sha256"] != hash {
                    return Err("frozen predictor hash mismatch".into());
                }
                let artifact = self
                    .model
                    .as_ref()
                    .ok_or("frozen predictor lacks prior archived model")?;
                let (identity, version) = artifact.identity()?;
                let joint = &artifact.joint;
                if predictor.artifact_sha256 != identity
                    || predictor.model_version != version
                    || predictor.value_sha256 != artifact.value_hash().ok()
                    || predictor.terminal_time != joint.options.end
                    || predictor.terminal_contract_sha256
                        != fingerprint(&(
                            artifact.time_origin_ns,
                            artifact.expires_ns,
                            joint.options.end,
                            &joint.exit,
                            &artifact.contract_hash,
                        ))?
                {
                    return Err(
                        "frozen predictor changes archived model/value/terminal identity".into(),
                    );
                }
                artifact
                    .model
                    .validate_joint(&joint.law, &predictor.posterior)?;
                if let Some((score_seq, posterior_hash)) = self.expected_posterior.take()
                    && (score_seq != seq
                        || fingerprint(&Some(&predictor.posterior))? != posterior_hash)
                {
                    return Err("scored posterior does not match next frozen predictor".into());
                }
                self.active = Some((seq, hash, predictor));
                self.frozen += 1;
            }
            "prediction_scored" => {
                require_fields(
                    record,
                    &[
                        "kind",
                        "schema",
                        "seq",
                        "before_sequence",
                        "clock_ns",
                        "predictor_sha256",
                        "semantics",
                        "observation_kind",
                        "observation_sha256",
                        "observation",
                        "canonical_frame",
                        "from_model_time",
                        "to_model_time",
                        "batches_before",
                        "batches_after",
                        "cumulative_before",
                        "log_likelihood",
                        "cumulative_after",
                        "posterior_sha256",
                        "numerical_error",
                        "baseline_log_likelihood",
                        "component_qualification",
                        "economic_qualification",
                    ],
                )?;
                let (frozen_seq, hash, predictor) = self
                    .active
                    .as_ref()
                    .ok_or("score lacks previously frozen predictor")?;
                let before_seq = required_u64(record, "before_sequence")?;
                if *frozen_seq > before_seq
                    || before_seq.checked_add(1) != Some(seq)
                    || record["predictor_sha256"] != *hash
                    || self.last_scored_sequence.is_some_and(|last| last >= seq)
                    || self.expected_posterior.is_some()
                    || record["semantics"] != mm_core::learning::PREDICTION_SEMANTICS
                    || !record["numerical_error"].is_null()
                    || !record["baseline_log_likelihood"].is_null()
                    || record["component_qualification"] != "Unknown"
                    || record["economic_qualification"] != "Unknown"
                {
                    return Err("score is not bound to a unique earlier frozen predictor".into());
                }
                let observation: mm_core::input::JointFrame =
                    serde_json::from_value(record["observation"].clone())
                        .map_err(|e| format!("invalid scored joint observation: {e}"))?;
                let frame: Option<mm_core::input::Frame> =
                    serde_json::from_value(record["canonical_frame"].clone())
                        .map_err(|e| format!("invalid scored canonical frame: {e}"))?;
                if record["observation_sha256"] != fingerprint(&(&observation, &frame))?
                    || observation.flow_id != predictor.flow_id
                {
                    return Err("score observation hash or active action flow mismatch".into());
                }
                if let Some(id) = observation.observation.identity() {
                    if predictor.posterior.consumed.iter().any(|old| old == id) {
                        return Err(
                            "duplicate observation cannot be another prediction sample".into()
                        );
                    }
                    if let Some(frame) = &frame
                        && (id.source != format!("{}/{}", frame.run_id, frame.source)
                            || id.epoch != frame.epoch
                            || id.sequence != frame.sequence
                            || id.receive_ns != frame.receive_ns
                            || id.evidence_sha256 != frame.evidence_hash)
                    {
                        return Err("joint score and raw source identities differ".into());
                    }
                }
                use mm_core::joint::belief_qvi::JointObservation;
                let observation_kind = match &observation.observation {
                    JointObservation::Public { .. } => "public_arrival",
                    JointObservation::Private { .. } => "private_notification",
                    JointObservation::Other { .. } => "other_arrival",
                    JointObservation::NoMessage {
                        coverage_complete, ..
                    } => {
                        if !coverage_complete {
                            return Err("uncovered silence cannot be a survival score".into());
                        }
                        "covered_no_message"
                    }
                    JointObservation::Side { .. } => "received_side_evidence",
                    JointObservation::Reconciliation { .. } => "exogenous_reconciliation",
                };
                let from = required_f64(record, "from_model_time")?;
                let to = required_f64(record, "to_model_time")?;
                let score = required_f64(record, "log_likelihood")?;
                let previous = required_f64(record, "cumulative_before")?;
                let cumulative = required_f64(record, "cumulative_after")?;
                if record["observation_kind"] != observation_kind
                    || from != predictor.posterior.time
                    || to < from
                    || to
                        != self
                            .model
                            .as_ref()
                            .ok_or("score lacks archived model clock")?
                            .model_time(observation.observation.receive_ns())?
                    || observation_kind == "covered_no_message" && to <= from
                    || required_u64(record, "batches_before")?.checked_add(1)
                        != Some(required_u64(record, "batches_after")?)
                    || previous + score != cumulative
                {
                    return Err(
                        "score changed time, semantics or canonical likelihood arithmetic".into(),
                    );
                }
                let posterior_hash = required_str(record, "posterior_sha256")?;
                if posterior_hash.len() != 64
                    || !posterior_hash.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err("score lacks resulting posterior identity".into());
                }
                self.expected_posterior = Some((seq, posterior_hash.into()));
                self.last_scored_sequence = Some(seq);
                let group = self
                    .by_kind
                    .entry((
                        predictor.artifact_sha256.clone(),
                        predictor.flow_id.clone(),
                        fingerprint(&observation.support)?,
                        observation_kind.into(),
                    ))
                    .or_default();
                group.0 += 1;
                group.1 += score;
                if !group.1.is_finite() {
                    return Err("prediction report log-score overflow".into());
                }
                if self.by_kind.len() > MAXIMUM_REPORT_IDENTITIES {
                    return Err("prediction report support capacity exceeded".into());
                }
                self.scored += 1;
            }
            "prediction_unscored" => {
                require_fields(
                    record,
                    &[
                        "kind",
                        "schema",
                        "seq",
                        "before_sequence",
                        "observation_sha256",
                        "observation_kind",
                        "predictor_sha256",
                        "batches_before",
                        "batches_after",
                        "reason",
                    ],
                )?;
                required_str(record, "reason")?;
                self.unscored += 1;
            }
            "prediction_invalidated" => {
                require_fields(
                    record,
                    &["kind", "schema", "seq", "predictor_sha256", "reason"],
                )?;
                let (_, hash, _) = self
                    .active
                    .as_ref()
                    .ok_or("prediction invalidation has no active predictor")?;
                if record["predictor_sha256"] != *hash || self.expected_posterior.is_some() {
                    return Err("prediction invalidation changes causal identity".into());
                }
                self.active = None;
                self.invalidated += 1;
            }
            _ => return Err("unknown prospective prediction record".into()),
        }
        Ok(())
    }
    fn finish(self) -> Result<Value> {
        if self.expected_posterior.is_some() {
            return Err("scored prediction is missing its resulting frozen posterior".into());
        }
        Ok(
            json!({"archived_models":self.models.len(),"frozen_predictors":self.frozen,
            "scored_observations":self.scored,"unscored_observations":self.unscored,"invalidations":self.invalidated,
            "log_scores_by_model_flow_support_semantics":self.by_kind.iter().map(|((model,flow,support,kind),(n,sum))|
                json!({"artifact_sha256":model,"flow_id":flow,"support_sha256":support,
                    "observation_kind":kind,"n":n,"sum_log_likelihood":sum,"mean_log_likelihood":sum / *n as f64}))
                .collect::<Vec<_>>(),
            "chronological_binding_verified":self.scored>0,
            "baseline_comparison":null,"continuous_numerical_error":null,
            "qualification":"Unknown",
            "scope":"Recorded total likelihood from the actual installed joint kernel and feature update; no synthesized probabilities or score decomposition. Reconciliation is an exogenous query, not notification survival. Canonical context requires the retained Core WAL. Different densities/measures and correlated observations cannot be pooled into statistical qualification."}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn report_recomputes_core_records_at_the_archive_cut_and_refuses_changed_evidence() {
        use mm_core::engine::{Engine, Event};
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let config: mm_core::engine::Config =
            serde_json::from_value(fixture["core"].clone()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let wal = directory.path().join("core.wal");
        let mut engine = Engine::create(&wal, config.clone(), 1 << 20).unwrap();
        let (sequence, chain_hash) = engine.learning_watermark().unwrap();
        let initialization_cut = crate::learning_store::CoreWatermark {
            sequence,
            chain_hash,
        };
        // Zero-valued accounting inputs exercise the real durable Core path;
        // they do not fabricate orders, fills, market samples or profitability.
        engine
            .apply(Event::Cash {
                id: "fixed-accounting-identity".into(),
                delta: 0,
                residual: 0,
                capital: false,
            })
            .unwrap();
        let rows = engine.take_learning();
        assert_eq!(rows.len(), 1);
        let (sequence, chain_hash) = engine.learning_watermark().unwrap();
        let cut = crate::learning_store::CoreWatermark {
            sequence,
            chain_hash,
        };
        let archive = directory.path().join("learning");
        let mut store = crate::learning_store::Store::open(archive.clone(), 1).unwrap();
        store.append_through(&rows, None, &cut).unwrap();
        engine
            .apply(Event::Cash {
                id: "after-archive-cut".into(),
                delta: 0,
                residual: 0,
                capital: false,
            })
            .unwrap();
        engine.learning_watermark().unwrap();
        let result = report(&config.contract, &archive, &wal, 1 << 20).unwrap();
        assert_eq!(result["core_recomputation"]["recomputed_records"], 1);
        assert_eq!(
            result["core_recomputation"]["joint_prediction_recomputation_verified"],
            false
        );
        assert_eq!(
            result["core_recomputation"]["model_qualification"],
            "Unknown"
        );
        // A complete empty archive covers only Initialize, even when the live
        // history has later records. Putting those later cash rows into a
        // checksummed early batch must never extend its declared coverage.
        let empty = directory.path().join("initialization-only");
        let mut empty_store = crate::learning_store::Store::open(empty.clone(), 1).unwrap();
        empty_store
            .append_through(&[], None, &initialization_cut)
            .unwrap();
        assert_eq!(
            report(&config.contract, &empty, &wal, 1 << 20).unwrap()["core_recomputation"]["recomputed_records"],
            0
        );
        let outside = directory.path().join("rows-beyond-cut");
        let mut outside_store = crate::learning_store::Store::open(outside.clone(), 1).unwrap();
        outside_store
            .append_through(&rows, None, &initialization_cut)
            .unwrap();
        assert!(
            report(&config.contract, &outside, &wal, 1 << 20)
                .unwrap_err()
                .contains("beyond its frozen Core cut")
        );
        // Empty terminal batches and exact duplicate batches add no sample.
        store.append_through(&[], Some(&cut), &cut).unwrap();
        let file = crate::learning_store::files(&archive).unwrap().remove(0);
        let bytes = std::fs::read(&file).unwrap();
        let last = bytes.split_inclusive(|b| *b == b'\n').last().unwrap();
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap()
            .write_all(last)
            .unwrap();
        assert_eq!(
            report(&config.contract, &archive, &wal, 1 << 20).unwrap()["core_recomputation"]["recomputed_records"],
            1
        );

        let mut later_contract = config.contract.clone();
        later_contract.identity.rules_version += 1;
        later_contract.limits.version = later_contract.identity.rules_version;
        if let Some(limits) = later_contract.market_limits.as_mut() {
            limits.version = later_contract.identity.rules_version;
        }
        engine
            .apply(Event::ContractChanged {
                contract: Box::new(later_contract),
            })
            .unwrap();
        engine.learning_watermark().unwrap();
        assert!(report(&config.contract, &archive, &wal, 1 << 20).is_ok());

        // A damaged post-cut append is irrelevant to the authenticated prefix.
        // Reading the whole history still rejects it; no repair is performed.
        let torn = directory.path().join("post-cut-torn.wal");
        std::fs::copy(&wal, &torn).unwrap();
        std::fs::OpenOptions::new()
            .append(true)
            .open(&torn)
            .unwrap()
            .write_all(&[1, 2, 3])
            .unwrap();
        assert!(report(&config.contract, &archive, &torn, 1 << 20).is_ok());
        assert!(
            Engine::inspect_history(
                &torn,
                1 << 20,
                mm_core::journal::TailPolicy::Strict,
                |_, _, _, _| Ok(())
            )
            .is_err()
        );
        let wrong_chain = directory.path().join("wrong-chain");
        let mut wrong_store = crate::learning_store::Store::open(wrong_chain.clone(), 1).unwrap();
        let mut wrong_cut = cut.clone();
        wrong_cut.chain_hash = "0".repeat(64);
        wrong_store.append_through(&rows, None, &wrong_cut).unwrap();
        assert!(
            report(&config.contract, &wrong_chain, &wal, 1 << 20)
                .unwrap_err()
                .contains("different Core WAL chain")
        );

        let mut other_contract = config.contract.clone();
        other_contract.identity.account = "another-account".into();
        if let Some(fees) = other_contract.fee_schedule.as_mut() {
            fees.account = other_contract.identity.account.clone();
        }
        assert!(report(&other_contract, &archive, &wal, 1 << 20).is_err());
        assert!(
            report(
                &config.contract,
                &archive,
                &directory.path().join("missing.wal"),
                1 << 20
            )
            .is_err()
        );
        for (name, records) in [
            ("omitted", vec![]),
            ("altered", {
                let mut altered = rows.clone();
                altered[0]["delta"] = json!(1);
                altered
            }),
        ] {
            let path = directory.path().join(name);
            let mut store = crate::learning_store::Store::open(path.clone(), 1).unwrap();
            // Fresh valid archive checksums cannot conceal semantic changes.
            store.append_through(&records, None, &cut).unwrap();
            let error = report(&config.contract, &path, &wal, 1 << 20).unwrap_err();
            assert!(error.contains("recomput"), "{error}");
        }
    }

    fn contract() -> mm_core::contracts::Contract {
        let c: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        serde_json::from_value(c["binding"]["contract"].clone()).unwrap()
    }
    fn predictor() -> mm_core::learning::FrozenPredictor {
        serde_json::from_value(json!({
            "schema":1,"semantics":mm_core::learning::PREDICTION_SEMANTICS,
            "artifact_sha256":"a".repeat(64),"model_version":"b".repeat(64),
            "value_sha256":null,"terminal_time":10.0,"terminal_contract_sha256":"c".repeat(64),
            "flow_id":"wait","posterior":{"known_mode":0,"known_order_keys":[],"known_commands":[],"known_coordinates":[],
                "time":1.0,"branches":[{"mass":1.0,"state":{"mode":0,"coordinates":[]},
                    "theta":{"masses":[1.0]},"path_risk":null,
                    "commands":[],"command_effects":[],"order_priority":[],"next_priority":0,
                    "pending":[],"order_keys":[],"accrued_wealth":0.0}],
                "consumed":[],"confirmed_fills":[],"received_fills":[],"completed_commands":[],"confirmed_completions":[],"terminal_claims":[]},
            "information":{"mode":0,"coordinates":[]},"risk_resources":[],
            "resource_state_sha256":"d".repeat(64),"account_state_sha256":"e".repeat(64),
            "execution_state_sha256":"f".repeat(64),"observation_state_sha256":"0".repeat(64),
            "source_state_sha256":"1".repeat(64),"authorization_sha256":"2".repeat(64),
            "proposal_sha256":null,"adapter_binding":null,
            "canonical_context":"retained_core_wal_at_record_sequence","numerical_error":null,
        })).unwrap()
    }
    fn score_record(predictor: &mm_core::learning::FrozenPredictor) -> Value {
        use mm_core::joint::controller::fingerprint;
        let observation = mm_core::input::JointFrame {
            observation: mm_core::joint::belief_qvi::JointObservation::NoMessage {
                receive_ns: 2_000_000_000,
                coverage_complete: true,
            },
            flow_id: "wait".into(),
            support: mm_core::contracts::SupportDomain {
                minimum_spread_ticks: 1,
                maximum_spread_ticks: 1_000,
                maximum_order_lots: 100,
                maximum_inventory_lots: 1_000,
                minimum_reference: 1,
                maximum_reference: 1_000_000_000,
                minimum_official_mark: 1,
                maximum_official_mark: 1_000_000_000,
                max_step_seconds: 0.01,
                max_steps: 100,
                tolerance: 1e-6,
                maximum_money_projection_error: 1e-9,
            },
            maximum_market_age_ns: 1,
        };
        json!({"kind":"prediction_scored","schema":1,"seq":2,"before_sequence":1,
            "clock_ns":2_000_000_000u64,"predictor_sha256":predictor.sha256().unwrap(),
            "semantics":mm_core::learning::PREDICTION_SEMANTICS,"observation_kind":"covered_no_message",
            "observation_sha256":fingerprint(&(&observation,Option::<mm_core::input::Frame>::None)).unwrap(),
            "observation":observation,"canonical_frame":null,"from_model_time":1.0,"to_model_time":2.0,
            "batches_before":0,"batches_after":1,"cumulative_before":0.0,
            "log_likelihood":-0.5,"cumulative_after":-0.5,"posterior_sha256":"3".repeat(64),
            "numerical_error":null,"baseline_log_likelihood":null,
            "component_qualification":"Unknown","economic_qualification":"Unknown"})
    }
    #[test]
    fn prediction_score_rejects_missing_or_future_frozen_identity() {
        let p = predictor();
        let record = score_record(&p);
        assert!(PredictionReport::default().consume(&record).is_err());
        let mut future = PredictionReport {
            active: Some((2, p.sha256().unwrap(), p.clone())),
            ..Default::default()
        };
        assert!(future.consume(&record).is_err());
    }
    #[test]
    fn prediction_rejects_old_schema_and_fabricated_error_or_baseline() {
        let p = predictor();
        let mut encoded = serde_json::to_value(&p).unwrap();
        encoded.as_object_mut().unwrap().remove("numerical_error");
        assert!(serde_json::from_value::<mm_core::learning::FrozenPredictor>(encoded).is_err());
        let mut p_error = p.clone();
        p_error.numerical_error = Some(0.0);
        assert!(p_error.validate().is_err());
        let mut record = score_record(&p);
        record["baseline_log_likelihood"] = json!(0.0);
        let mut report = PredictionReport {
            active: Some((1, p.sha256().unwrap(), p)),
            ..Default::default()
        };
        assert!(report.consume(&record).is_err());
    }
    #[test]
    fn prediction_duplicates_and_reconciliation_are_not_survival_samples() {
        use mm_core::joint::{
            belief_qvi::{JointObservation, ObservationIdentity},
            controller::fingerprint,
        };
        let mut p = predictor();
        let identity = ObservationIdentity {
            source: "private/history".into(),
            epoch: 1,
            sequence: 1,
            receive_ns: 2_000_000_000,
            evidence_sha256: "9".repeat(64),
        };
        p.posterior.consumed.push(identity.clone());
        let mut record = score_record(&p);
        let mut observation: mm_core::input::JointFrame =
            serde_json::from_value(record["observation"].clone()).unwrap();
        observation.observation = JointObservation::Reconciliation {
            identity,
            legs: vec![],
            completions: vec![],
        };
        record["observation"] = serde_json::to_value(&observation).unwrap();
        record["observation_sha256"] =
            json!(fingerprint(&(&observation, Option::<mm_core::input::Frame>::None)).unwrap());
        record["observation_kind"] = json!("exogenous_reconciliation");
        let mut duplicate = PredictionReport {
            active: Some((1, p.sha256().unwrap(), p.clone())),
            ..Default::default()
        };
        assert!(duplicate.consume(&record).is_err());
        p.posterior.consumed.clear();
        record["predictor_sha256"] = json!(p.sha256().unwrap());
        record["observation_kind"] = json!("covered_no_message");
        let mut mislabeled = PredictionReport {
            active: Some((1, p.sha256().unwrap(), p)),
            ..Default::default()
        };
        assert!(mislabeled.consume(&record).is_err());
    }
    #[test]
    fn repeated_fills_and_late_fees_use_one_ledger_trade() {
        let dir = tempfile::tempdir().unwrap();
        let fill = json!({"kind":"fill","seq":1,"receive_ns":1,"order_id":7,"trade":{
            "symbol":"BTCUSDC","id":1,"side":1,"price":100,"quantity":2,"fee":null,"fee_residual":0}});
        let mut fee = fill.clone();
        fee["kind"] = json!("fill_fee");
        fee["trade"]["fee"] = json!(3);
        let mut store = crate::learning_store::Store::open(dir.path().into(), 1).unwrap();
        store
            .append_through(
                &[fill.clone(), fill, fee],
                None,
                &crate::learning_store::CoreWatermark {
                    sequence: 4,
                    chain_hash: "a".repeat(64),
                },
            )
            .unwrap();
        let r = summarize_archive(&contract(), dir.path()).unwrap();
        assert_eq!(r["kpi"]["fills"], 1);
        assert_eq!(r["kpi"]["open_position_atoms"], "2");
        assert_eq!(r["kpi"]["unknown_fee_fills"], 0);
        assert!(r["kpi"]["net_trading_wealth"].is_null());
        assert_eq!(r["kpi"]["fees"], json!(0.0003));
    }
    #[test]
    fn core_batches_preserve_one_fill_and_later_fee() {
        let dir = tempfile::tempdir().unwrap();
        let fill = json!({"kind":"fill","seq":2,"receive_ns":1,"order_id":7,"trade":{
            "symbol":"BTCUSDC","id":1,"side":1,"price":100,"quantity":2,"fee":null,"fee_residual":0}});
        let mut fee = fill.clone();
        fee["kind"] = json!("fill_fee");
        fee["seq"] = json!(4);
        fee["trade"]["fee"] = json!(3);
        let first = crate::learning_store::CoreWatermark {
            sequence: 2,
            chain_hash: "a".repeat(64),
        };
        let next = crate::learning_store::CoreWatermark {
            sequence: 5,
            chain_hash: "b".repeat(64),
        };
        let mut store = crate::learning_store::Store::open(dir.path().into(), 1).unwrap();
        store.append_through(&[fill], None, &first).unwrap();
        store.append_through(&[fee], Some(&first), &next).unwrap();
        let r = summarize_archive(&contract(), dir.path()).unwrap();
        assert_eq!(r["kpi"]["fills"], 1);
        assert_eq!(r["kpi"]["fees"], json!(0.0003));
        assert_eq!(r["records"], 2);
    }
    #[test]
    fn incomplete_markout_timing_and_torn_tail_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let records = [
            json!({"kind":"fill","seq":1,"receive_ns":1,"order_id":7,"trade":{
            "symbol":"BTCUSDC","id":1,"side":1,"price":100,"quantity":2,"fee":0,"fee_residual":0}}),
            json!({"kind":"markout","seq":2,"order_id":7,"trade_id":1,"horizon_s":1,
                "mark_receive_ns":1_000_000_001u64,"mark_price_atoms":101,"fill_price":100,"side":1}),
        ];
        let mut store = crate::learning_store::Store::open(dir.path().into(), 1).unwrap();
        store
            .append_through(
                &records,
                None,
                &crate::learning_store::CoreWatermark {
                    sequence: 2,
                    chain_hash: "a".repeat(64),
                },
            )
            .unwrap();
        assert!(
            summarize_archive(&contract(), dir.path())
                .unwrap_err()
                .contains("timing schema")
        );

        let current = tempfile::tempdir().unwrap();
        let mut store = crate::learning_store::Store::open(current.path().into(), 1).unwrap();
        store
            .append_through(
                &[],
                None,
                &crate::learning_store::CoreWatermark {
                    sequence: 1,
                    chain_hash: "a".repeat(64),
                },
            )
            .unwrap();
        assert!(summarize_archive(&contract(), current.path()).is_ok());
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(current.path().join("evidence-1-0001.ndjson"))
            .unwrap()
            .write_all(b"{")
            .unwrap();
        assert!(summarize_archive(&contract(), current.path()).is_err());
    }
    #[test]
    fn markout_horizons_and_amended_order_attribution_remain_separate() {
        let dir = tempfile::tempdir().unwrap();
        let records = vec![
            json!({"kind":"decision","seq":1,"proposal":{}}),
            json!({"kind":"command","seq":1,"command":{"action":{"Post":{"key":{"id":7}}}}}),
            json!({"kind":"fill","seq":2,"receive_ns":1,"order_id":7,"trade":{
                "symbol":"BTCUSDC","id":1,"side":1,"price":100,"quantity":2,"fee":0,"fee_residual":0}}),
            json!({"kind":"decision","seq":3,"proposal":{}}),
            json!({"kind":"command","seq":3,"command":{"action":{"Amend":{"key":{"id":7}}}}}),
            json!({"kind":"markout","seq":4,"order_id":7,"trade_id":1,"horizon_s":1,
                "mark_receive_ns":1_000_000_001u64,"due_ns":1_000_000_001u64,"observation_delay_ns":0,
                "sampling":"first_observed_mark_at_or_after_horizon","mark_price_atoms":101,"fill_price":100,"side":1}),
            json!({"kind":"markout","seq":5,"order_id":7,"trade_id":1,"horizon_s":10,
                "mark_receive_ns":10_000_000_001u64,"due_ns":10_000_000_001u64,"observation_delay_ns":0,
                "sampling":"first_observed_mark_at_or_after_horizon","mark_price_atoms":99,"fill_price":100,"side":1}),
            json!({"kind":"fill","seq":6,"receive_ns":20_000_000_000u64,"order_id":7,"trade":{
                "symbol":"BTCUSDC","id":2,"side":1,"price":100,"quantity":2,"fee":0,"fee_residual":0}}),
        ];
        let mut store = crate::learning_store::Store::open(dir.path().into(), 1).unwrap();
        store
            .append_through(
                &records,
                None,
                &crate::learning_store::CoreWatermark {
                    sequence: 6,
                    chain_hash: "a".repeat(64),
                },
            )
            .unwrap();
        let result = summarize_archive(&contract(), dir.path()).unwrap();
        let first = &result["decisions"][0];
        assert_eq!(first["fills"], 1);
        assert_eq!(
            first["realized_markout_bp_by_horizon_s"]["1"]["mean"],
            100.0
        );
        assert_eq!(
            first["realized_markout_bp_by_horizon_s"]["10"]["mean"],
            -100.0
        );
        assert!(first.get("realized_markout_bp_mean").is_none());
        assert_eq!(result["decisions"][1]["fills"], 0);
        assert_eq!(result["fills_without_unique_decision_attribution"], 1);
    }
}
