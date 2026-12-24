//! Public JSONL input plus unsigned Binance time measurements. No daemon, driver, authority, keys, account
//! reconciliation or execution transport. A run cannot resume an older cut.
use crate::{
    Result,
    daemon::ConfigFile,
    model_lifecycle::{Lifecycle, host::Host},
    protocol::market::Scope,
    session::Session,
};
use mm_core::engine::Engine;
use std::{
    io::{BufRead, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::Path,
    sync::Arc,
    time::Instant,
};

fn report(engine: &mut Engine, lifecycle: &Lifecycle, out: &mut impl Write) -> Result<()> {
    let intervals = engine.drain_research();
    let state = engine.state();
    let now = state.clock_ns;
    let mut value = state.hawkes_diagnostics(now);
    value["math_cost"] = mm_core::joint::timing::snapshot();
    value["intervals"] = intervals;
    let status = lifecycle.study_status();
    value["pipeline"] = serde_json::json!({
        "fit_diagnostics": status.learning.as_ref().and_then(|v|v.study_fit.as_ref()),
        "published": status.published_hawkes,
        "installed": status.installed_hawkes,
        "parameter_installs": status.hawkes_parameter_installs,
        "model_installs": status.installs,
        "control_installs": status.control_installs,
        "refusal": status.refusal,
        "cost": status.learning.as_ref().map(|v| &v.cost),
        "last_resync_error": status.learning.as_ref().and_then(|v| v.last_resynchronized_failure.as_ref()),
        "resynchronizations": status.learning.as_ref().map(|v| v.resynchronizations),
        "solves": status.learning.as_ref().map(|v|v.solves),
        "awaits": status.learning.as_ref().and_then(|v| v.solve_awaits.as_ref()),
        "last_error": status.learning.as_ref().and_then(|v| v.last_solve_error.as_ref()),
    });
    value["study_inputs"] = serde_json::json!({
        "reference": state.reference_price.is_some(),
        "mark": state.current_official_mark().is_some(),
        "mark_until_ns": state.current_mark_until_ns(now),
        "depth_coverage": state.has_current_depth_coverage(),
        "depth_until_ns": state.current_depth_until_ns(now),
        "book_health": state.system_health.as_ref().map(|h| &h.book),
        "clock_until_ns": state.authority_sources.get("/fapi/v1/time").and_then(|p| p.valid_until_ns),
        "authority_faults": &state.authority_faults,
    });
    serde_json::to_writer(&mut *out, &value).map_err(|e| e.to_string())?;
    out.write_all(b"\n")
        .and_then(|_| out.flush())
        .map_err(|e| e.to_string())
}

pub fn run(mut config: ConfigFile, output: &Path, limit: usize) -> Result<()> {
    // The config supplies the same contract, units, support and resource
    // budgets as the production parser. Never load an approved service file
    // via its launch path or follow any configured service-state path.
    let mut policy = config
        .model_lifecycle
        .clone()
        .ok_or("missing model policy")?;
    policy.recovery = None;
    config.model_lifecycle = Some(policy.clone());
    config.core.mandate.operating = None;
    config.control_socket = None;
    config.status_socket = None;
    config
        .public_learning
        .as_ref()
        .ok_or("missing public policy")?
        .spec(&config.core.contract.limits)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(output)
        .map_err(|e| format!("fresh study directory: {e}"))?;
    config.core_wal = output.join("public-study.wal");
    config.stop_file = output.join("stop");
    let mut engine = Engine::create(
        &config.core_wal,
        config.core.clone(),
        config.maximum_record_bytes,
    )?;
    engine.fit_journal_to_disk(config.maximum_core_wal_bytes)?;
    config.binding.bind_engine(&mut engine)?;
    let binding = config.binding.clone();
    let scope = Scope::new(&binding.contract.identity, *binding.contract.units());
    crate::network::arm(output)?;
    let admission = std::time::Duration::from_millis(config.execution.maximum_admission_ms);
    let timeout = std::time::Duration::from_millis(config.execution.network_timeout_ms()?);
    let client = crate::rest::Client::new(binding.venue, binding.environment, timeout, limit)?;
    let host = Host::public_research(Arc::new(config), &mut engine)?;
    let mut session = Session::new(binding.clone(), &engine)?;
    session.defer_economic_review();
    session.configure_model(&policy);
    mm_core::joint::timing::enable();
    let mut lifecycle = Lifecycle::start(policy, &binding, output, Some(host))?;
    let mut input = std::io::stdin().lock();
    let mut out = std::io::stdout().lock();
    let mut line = String::new();
    // One line per accepted input including the bridge. Never reconstruct
    // local visibility by sorting exchange timestamps across streams.
    let mut tape = std::io::BufWriter::new(std::fs::File::create_new(output.join("visibility.tsv"))
        .map_err(|e| e.to_string())?);
    let mut depth_seq = None;
    // Optional typed trace in the fresh public study directory. Never
    // enabled by the trader. Times refer to this process's stdin receipt.
    let mut trace = if std::env::var_os("MM_STUDY_SERVICE_TRACE").as_deref()
        == Some(std::ffi::OsStr::new("1")) {
        let file = std::fs::File::create_new(output.join("service.jsonl")).map_err(|e| e.to_string())?;
        let mut writer = std::io::BufWriter::new(file);
        let units = binding.contract.units();
        writeln!(writer, "{}", serde_json::json!({"tick":units.tick,"lot":units.lot}))
            .map_err(|e|e.to_string())?;
        Some(writer)
    } else { None };
    let mut snapshot_due = true;
    let mut last_report = Instant::now();
    // Stdin receipt time is not the upstream socket or exchange time.
    // Keep study time monotonic even if the wall clock is adjusted.
    let start = Instant::now();
    let origin = crate::rest::system_wall_ns()?;
    let elapsed = || -> Result<u64> {
        origin.checked_add(u64::try_from(start.elapsed().as_nanos()).map_err(|_| "study elapsed clock overflow")?)
            .ok_or_else(|| "study clock overflow".into())
    };
    let mut refresh_at = origin;
    loop {
        line.clear();
        let bytes = (&mut input)
            .take(limit as u64 + 1)
            .read_line(&mut line)
            .map_err(|e| e.to_string())?;
        if bytes == 0 {
            break;
        }
        if bytes > limit {
            return Err("study packet exceeds --maximum-bytes".into());
        }
        let raw = line.trim_end();
        if raw == "disconnect" {
            if let Some(w) = &mut trace { writeln!(w, "null").map_err(|e|e.to_string())?; }
            session.disconnect_public(&mut engine, "study public transport disconnected")?;
            engine.commit_pending()?;
            snapshot_due = true;
            continue;
        }
        let read_ns = elapsed()?;
        let mut now = read_ns;
        if now >= refresh_at {
            let (response, sent, received) = client.binance_server_time()?;
            let receipt = elapsed()?;
            if response.status != 200 || !response.complete {
                return Err(format!("public time response incomplete or HTTP {}",response.status));
            }
            let offset = crate::rest::binance_clock_offset(sent, received, &response.body)?;
            crate::rest::check_binance_clock(offset)?;
            let (uncertainty, life_ms) = crate::clock_check::calibrate(offset)?;
            let until = life_ms.checked_mul(1_000_000).and_then(|life|now.checked_add(life))
                .filter(|&end| end>receipt).ok_or("expired public clock proof")?;
            let proof = crate::clock_check::clock_observation(
                &engine.state().config.contract, &response.body, receipt, now,
                crate::rest::system_wall_ms()?.checked_mul(1_000_000).ok_or("clock anchor overflow")?,
                received.checked_add_signed(offset.0).ok_or("server timestamp overflow")?,
                Some(until), offset, Some(uncertainty), admission, timeout)?;
            engine.apply(mm_core::engine::Event::AuthorityObservation(proof))?;
            engine.commit_pending()?;
            refresh_at = until.saturating_sub(receipt-now);
            now = elapsed()?;
        }
        let wall = crate::rest::system_wall_ns()?;
        let frame = if snapshot_due {
            scope.snapshot(raw.as_bytes())?
        } else {
            scope.frame(raw, now)?
        };
        if frame.event.is_err() {
            return Err("invalid public study packet".into());
        }
        if let Some(w) = &mut trace {
            use crate::protocol::market::Content;
            let event = frame.event.as_ref().map_err(|_| "invalid trace event")?;
            let value = match &event.content {
                Content::Trade(t) => Some(serde_json::json!({"trade":t})),
                Content::Facts(facts) => facts.iter().find_map(|f| match f {
                    mm_core::input::Fact::Ticker(t) => Some(serde_json::json!({"book":t})),
                    _ => None,
                }),
                _ => None,
            };
            if let Some(mut v) = value {
                v["receive_ns"] = now.into();
                v["transaction_ms"] = event.source.transaction_ms.into();
                v["event_ms"] = event.source.event_ms.into();
                v["wall_ns"] = wall.into();
                v["sequence"] = event.source.native_sequence.into();
                writeln!(w, "{v}").map_err(|e|e.to_string())?;
            }
        }
        session.public_decoded_at(
            &mut engine,
            frame,
            now,
            now,
            // Explicit disconnect already advances the canonical ingress
            // epoch. The pipe does not supply a socket connection ID.
            None,
            Some(wall),
            Some(now),
        )?;
        if let Some(reason) = engine.state().book.invalid.as_ref() {
            return Err(format!(
                "invalid study book, fresh bridge required: {reason}"
            ));
        }
        let mut events = [0u64;4];
        if let Some((seq, _, marks)) = &engine.state().public_prints.depth_packet
            && depth_seq != Some(*seq)
        {
            depth_seq = Some(*seq);
            for (kind, _) in marks.iter() {
                if let Some(i @ 2..=5) = kind.ladder_index() { events[i-2] += 1; }
            }
        }
        writeln!(tape, "{read_ns}\t{now}\t{wall}\t{}\t{}\t{}\t{}",events[0],events[1],events[2],events[3])
            .map_err(|e|e.to_string())?;
        snapshot_due = false;
        engine.commit_pending()?;
        let previous = lifecycle.study_status().hawkes_parameter_installs;
        lifecycle.tick(&mut engine, &mut session, now)?;
        engine.commit_pending()?;
        if previous != lifecycle.study_status().hawkes_parameter_installs
            || last_report.elapsed() >= crate::model_lifecycle::STUDY_REPORT_INTERVAL
        {
            lifecycle.publish_status();
            report(&mut engine, &lifecycle, &mut out)?;
            last_report = Instant::now();
        }
    }
    tape.flush().map_err(|e|e.to_string())?;
    if let Some(w) = &mut trace { w.flush().map_err(|e|e.to_string())?; }
    lifecycle.publish_status();
    report(&mut engine, &lifecycle, &mut out)
}
