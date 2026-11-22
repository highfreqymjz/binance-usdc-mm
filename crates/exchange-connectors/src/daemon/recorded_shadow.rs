//! Drive the normal no-send lifecycle from a complete public evidence segment.
//! Run on the collection host. No transport or execution driver is constructed.
use super::*;
use std::os::unix::fs::DirBuilderExt;

pub fn run(
    config: ConfigFile,
    source: &Path,
    output: &Path,
    through_recording: bool,
) -> Result<serde_json::Value> {
    config.validate()?;
    if config.private
        || config.execution.is_some()
        || config.control_socket.is_some()
        || config.model_release.is_some()
        || config.model_release_file.is_some()
    {
        return Err("recorded Shadow needs a public lifecycle instance".into());
    }
    let mut policy = config.model_lifecycle.ok_or("missing lifecycle policy")?;
    policy.directory = None;
    let horizon = policy
        .mandate
        .get("expires_ns")
        .and_then(|x| x.as_u64())
        .ok_or("missing T")?;
    if config.core.mandate.expires_ns != Some(horizon) {
        return Err("recorded Shadow requires matching finite T".into());
    }
    let mut reader = mm_core::journal::FileReader::open(source, config.maximum_record_bytes)?;
    if !reader.header().first_file {
        return Err("recording must begin at journal origin".into());
    }
    let first = reader.next().ok_or("empty evidence WAL")??;
    let binding_hash = mm_core::joint::controller::fingerprint(&config.binding)?;
    if first
        .payload
        .get("Initialize")
        .and_then(|x| x.get("binding_hash"))
        .and_then(|x| x.as_str())
        != Some(binding_hash.as_str())
    {
        return Err("recording binding mismatch".into());
    }
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(output)
        .map_err(|e| e.to_string())?;
    let wal = output.join("core.wal");
    let mut engine = Engine::create(&wal, config.core, config.maximum_record_bytes)?;
    engine.set_journal_maximum_bytes(config.maximum_core_wal_bytes)?;
    config.binding.bind_engine(&mut engine)?;
    let mut session = Session::new(config.binding.clone(), &engine)?;
    session.enable_decision_shadow();
    session.set_observation_tap(Some(crate::session::ObservationTap {
        schema: policy.schema()?,
        batches: vec![],
    }));
    let mut lifecycle = crate::model_lifecycle::Lifecycle::start(
        policy,
        &config.binding,
        output,
        &wal,
        config.maximum_record_bytes,
        true,
    )?;
    let mut active: Option<mm_core::contracts::ModelRelease> = None;
    let mut records = 0u64;
    let mut evaluations = 0u64;
    let mut first_fit_failure = None;
    let mut stop_reason = "source_end";
    let mut last_traced_artifact = None;
    for row in reader.by_ref() {
        let row = row?;
        let event: Evidence = serde_json::from_value(row.payload).map_err(|e| e.to_string())?;
        let record = match event {
            Evidence::Input(record) => record,
            Evidence::Stopped { .. } => {
                stop_reason = "source_stopped";
                break;
            }
            Evidence::Fault { private: false, .. } => {
                session.disconnect(&mut engine, false)?;
                continue;
            }
            _ => return Err("unexpected record in public evidence WAL".into()),
        };
        if record.symbol != config.binding.contract.identity.instrument
            || record.venue != config.binding.venue
            || record.environment != config.binding.environment
        {
            return Err("foreign public recording".into());
        }
        let at = record.receive_ns.max(engine.state().clock_ns);
        let raw = record.raw.as_deref().map(str::as_bytes);
        match record.kind.as_str() {
            "public" => {
                session.public_provenance_at(
                    &mut engine,
                    raw.ok_or("original public wire bytes absent")?,
                    record.receive_ns,
                    at,
                    Some(record.connection),
                    record.wall_time_ns,
                )?;
            }
            "public_heartbeat" => {
                session.transport_at(&mut engine, false, record.receive_ns, at)?;
            }
            "disconnect" => {
                session.disconnect(&mut engine, false)?;
            }
            "exchange_rules" | "server_time" => {
                let authority = record.validate_authority()?;
                let body = raw.ok_or("original authority bytes absent")?;
                let offset = if record.kind == "server_time" {
                    Some(crate::rest::binance_clock_offset(
                        record.payload["sent_ms"]
                            .as_u64()
                            .ok_or("missing clock send time")?,
                        record.payload["received_ms"]
                            .as_u64()
                            .ok_or("missing clock receive time")?,
                        body,
                    )?)
                } else {
                    None
                };
                session.official_at_with_validity(
                    &mut engine,
                    &authority.endpoint,
                    body,
                    record.receive_ns,
                    record.wall_time_ns,
                    offset,
                    authority.valid_until_ns,
                )?;
            }
            "official_unavailable" => {
                let authority = record.validate_authority()?;
                engine.apply(Event::AuthorityUnavailable {
                    endpoint: authority.endpoint.clone(),
                    reason: authority.error.clone().ok_or("missing refusal")?,
                    now_ns: at,
                })?;
            }
            _ => return Err(format!("unsupported public recording kind {}", record.kind)),
        }
        lifecycle.pace_recorded_input()?;
        lifecycle.observe(
            &mut session,
            if record.kind == "public" { raw } else { None },
        );
        records += 1;
        let notes = lifecycle.poll_workers(&mut engine, at)?;
        let old = active.as_ref().map(|r| r.artifact_hash.clone());
        for note in
            notes
                .into_iter()
                .chain(lifecycle.tick(&mut engine, &mut session, &mut active, at)?)
        {
            eprintln!("record {} {:?} {}", row.sequence, note.phase, note.detail);
        }
        if let Some(r) = &active
            && old.as_ref() != Some(&r.artifact_hash)
        {
            reserve_shadow_protection(&mut engine, r)?;
        }
        session.tick_model(&mut engine, at)?;
        let previous_evaluations = evaluations;
        for evaluation in session.take_shadow_evaluations() {
            evaluations += 1;
            let artifact = active.as_ref().map(|r| r.artifact_hash.as_str());
            // Keep the first evaluation of each active release, not a copy
            // of every proposal in a potentially long retrospective run.
            if evaluations == 1 || artifact != last_traced_artifact.as_deref() {
                eprintln!(
                    "{}",
                    serde_json::json!({
                        "evaluation_sequence": evaluation.sequence,
                        "at": evaluation.evaluated_ns,
                        "elapsed_ns": evaluation.decision_elapsed_ns,
                        "artifact_hash": artifact,
                        "proposal": evaluation.proposal,
                        "send_authorized": false,
                    })
                );
                last_traced_artifact = artifact.map(str::to_owned);
            }
        }
        if records % 256 == 0 || (previous_evaluations == 0 && evaluations > 0) {
            lifecycle.write_status(output);
        }
        if let Some(reason) = &lifecycle.status().last_fit_failure {
            if first_fit_failure.is_none() {
                first_fit_failure = Some(reason.clone());
            }
            if !through_recording {
                stop_reason = "first_fit_failure";
                break;
            }
        }
        if evaluations > 0 && !through_recording {
            stop_reason = "first_evaluation";
            break;
        }
    }
    if reader.torn().is_some() {
        return Err("torn public evidence record".into());
    }
    engine.journal_cut()?;
    lifecycle.write_status(output);
    let (decisions, proposals) = session.decisions();
    Ok(serde_json::json!({
        "source": "recorded_public_wal",
        "stop_reason": stop_reason,
        "records": records,
        "evaluations": evaluations,
        "decisions": decisions,
        "proposals": proposals,
        "compute_deadlines": session.compute_deadlines(),
        "first_fit_failure": first_fit_failure,
        "status": lifecycle.status(),
        "send_authorized": false,
    }))
}
