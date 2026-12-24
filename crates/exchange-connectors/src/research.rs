//! Public JSONL input plus unsigned Binance time measurements. No daemon, driver, authority, keys, account
//! reconciliation or execution transport. A run cannot resume an older cut.
mod native;
mod conditional;
use crate::{
    Result,
    daemon::ConfigFile,
    model_lifecycle::{Lifecycle, host::Host},
    protocol::market::{Content, Scope},
    session::{PublicArrival, Session},
};
use mm_core::engine::Engine;
use std::{
    io::{BufRead, Read, Write},
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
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
        "timings": status.timings,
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

fn received(record: crate::stream::Record) -> Result<PublicArrival> {
    let crate::stream::Record { connection, receive_ns, sampled_receive_ns, wall_time_ns, body } = record;
    let crate::stream::Body::Public(frame) = body else {
        return Err("unexpected public record".into());
    };
    Ok(PublicArrival { frame: *frame, receive_ns, connection: Some(connection), wall_time_ns, sampled_receive_ns })
}

/// The prices and exchange time of a quote.
fn quote_of(arrival: &PublicArrival) -> Option<([i64; 2], u64)> {
    let event = arrival.frame.event.as_ref().ok()?;
    match &event.content {
        Content::Ticker(x) => Some(([x.bid, x.ask], event.source.transaction_ms?)),
        _ => None,
    }
}

fn trace_arrival(out: &mut impl Write, arrival: &PublicArrival) -> Result<()> {
    let event = arrival.frame.event.as_ref().map_err(|_| "invalid trace event")?;
    let mut v = match &event.content {
        Content::Trade(t) => serde_json::json!({"trade":t}),
        Content::Ticker(t) => serde_json::json!({"book":t}),
        _ => return Ok(()),
    };
    v["receive_ns"] = arrival.receive_ns.into();
    v["transaction_ms"] = event.source.transaction_ms.into();
    v["event_ms"] = event.source.event_ms.into();
    v["wall_ns"] = arrival.wall_time_ns.into();
    v["sequence"] = event.source.native_sequence.into();
    writeln!(out, "{v}").map_err(|e| e.to_string())
}

/// Take from a service configuration what a study may not have: recovery,
/// operating authority and every service path.
pub(crate) fn confine(config: &mut ConfigFile, output: &Path) -> Result<crate::model_lifecycle::Policy> {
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
    config.core_wal = output.join("public-study.wal");
    config.stop_file = output.join("stop");
    Ok(policy)
}

pub fn run(mut config: ConfigFile, output: &Path, limit: usize) -> Result<()> {
    let policy = confine(&mut config, output)?;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(output)
        .map_err(|e| format!("fresh study directory: {e}"))?;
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
    if std::env::var_os("MM_PUBLIC_SECONDS").is_some() {
        config.prepare_public_stream()?;
    }
    let config = Arc::new(config);
    let host = Host::public_research(config.clone(), &mut engine)?;
    let first_cut=engine.wal_sequence();
    let capture=cut_tape(output,std::env::var_os("MM_PUBLIC_CUTS"))
        .map(|path|engine.record_public_cuts(&path,config.maximum_record_bytes)).transpose()?;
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
    let mut tape = std::io::BufWriter::new(
        std::fs::File::create_new(output.join("visibility.tsv")).map_err(|e| e.to_string())?,
    );
    let mut stage = std::io::BufWriter::new(
        std::fs::File::create_new(output.join("stages.tsv")).map_err(|e| e.to_string())?,
    );
    let mut probe=conditional::Probe::open(output)?;
    let mut depth_seq = None;
    // Optional typed trace in the fresh public study directory. Never
    // enabled by the trader. Times refer to this process's stdin receipt.
    let mut trace = if std::env::var_os("MM_STUDY_SERVICE_TRACE").as_deref()
        == Some(std::ffi::OsStr::new("1"))
    {
        let file =
            std::fs::File::create_new(output.join("service.jsonl")).map_err(|e| e.to_string())?;
        let mut writer = std::io::BufWriter::new(file);
        let units = binding.contract.units();
        writeln!(
            writer,
            "{}",
            serde_json::json!({"tick":units.tick,"lot":units.lot})
        )
        .map_err(|e| e.to_string())?;
        Some(writer)
    } else {
        None
    };
    let mut snapshot_due = true;
    let mut last_report = Instant::now();
    // Stdin receipt time is not the upstream socket or exchange time.
    // Keep study time monotonic even if the wall clock is adjusted.
    let start = Instant::now();
    let origin = crate::rest::system_wall_ns()?;
    let elapsed = || -> Result<u64> {
        origin
            .checked_add(
                u64::try_from(start.elapsed().as_nanos())
                    .map_err(|_| "study elapsed clock overflow")?,
            )
            .ok_or_else(|| "study clock overflow".into())
    };
    let mut source = native::open(&config, &engine, output, start, origin, limit)?;
    let mut first = None;
    // Taken off the queue but not part of the run before it.
    let mut held = None;
    let mut refresh_at = origin;
    loop {
        let mut packet = None;
        let raw = if let Some(src) = &mut source {
            let Some(record) = held.take().or_else(|| src.recv()) else {
                src.finish()?;
                return Err("native public source ended early".into());
            };
            let begin = *first.get_or_insert(record.receive_ns);
            if std::time::Duration::from_nanos(record.receive_ns - begin) >= src.duration {
                src.finish()?;
                break;
            }
            packet = Some(record);
            ""
        } else {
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
                if let Some(w) = &mut trace {
                    writeln!(w, "null").map_err(|e| e.to_string())?;
                }
                session.disconnect_public(&mut engine, "study public transport disconnected")?;
                engine.commit_pending()?;
                snapshot_due = true;
                continue;
            }
            raw
        };
        let read_ns = elapsed()?;
        let mut now = read_ns;
        if now >= refresh_at {
            let (response, sent, received) = client.binance_server_time()?;
            let receipt = elapsed()?;
            if response.status != 200 || !response.complete {
                return Err(format!(
                    "public time response incomplete or HTTP {}",
                    response.status
                ));
            }
            let offset = crate::rest::binance_clock_offset(sent, received, &response.body)?;
            crate::rest::check_binance_clock(offset)?;
            let (uncertainty, life_ms) = crate::clock_check::calibrate(offset)?;
            let until = life_ms
                .checked_mul(1_000_000)
                .and_then(|life| now.checked_add(life))
                .filter(|&end| end > receipt)
                .ok_or("expired public clock proof")?;
            let proof = crate::clock_check::clock_observation(
                &engine.state().config.contract,
                &response.body,
                receipt,
                now,
                crate::rest::system_wall_ms()?
                    .checked_mul(1_000_000)
                    .ok_or("clock anchor overflow")?,
                received
                    .checked_add_signed(offset.0)
                    .ok_or("server timestamp overflow")?,
                Some(until),
                offset,
                Some(uncertainty),
                admission,
                timeout,
            )?;
            engine.apply(mm_core::engine::Event::AuthorityObservation(proof))?;
            engine.commit_pending()?;
            refresh_at = until.saturating_sub(receipt - now);
            now = elapsed()?;
        }
        let wall = crate::rest::system_wall_ns()?;
        let arrival = if let Some(record) = packet {
            received(record)?
        } else {
            PublicArrival {
                frame: if snapshot_due { scope.snapshot(raw.as_bytes())? } else { scope.frame(raw, now)? },
                receive_ns: now, connection: None, wall_time_ns: Some(wall), sampled_receive_ns: Some(now),
            }
        };
        if arrival.frame.event.is_err() {
            return Err("invalid public study packet".into());
        }
        if let Some(w) = &mut trace { trace_arrival(w, &arrival)?; }
        let mut tick_origin = quote_of(&arrival);
        let decoded = elapsed()?;
        // Taken, applied at, decoded: a row below for every quote of the run.
        let mut frames = vec![[read_ns, now, decoded]];
        let mut failed = None;
        let duration = source.as_ref().map(|src| src.duration);
        session.public_arrivals_at(&mut engine, arrival, now, &mut |state| {
            let src = source.as_mut()?;
            let at = match elapsed() {
                Ok(at) => at,
                Err(reason) => { failed = Some(reason); return None; }
            };
            let record = src.next_quote(&mut held, at, first.zip(duration))?;
            let take = || -> Result<PublicArrival> {
                let next = received(record)?;
                if let Some(w) = &mut trace { trace_arrival(w, &next)?; }
                if let (Some(p), Some((px, tx))) = (&mut probe, tick_origin) {
                    p.record(state, px, tx, &elapsed)?;
                }
                tick_origin = quote_of(&next);
                frames.push([at, at, elapsed()?]);
                Ok(next)
            };
            match take() {
                Ok(next) => Some((next, at)),
                Err(reason) => { failed = Some(reason); None }
            }
        })?;
        if let Some(reason) = failed { return Err(reason); }
        // The run's last apply time.
        let now = frames.last().map_or(now, |row| row[1]);
        if let Some(reason) = engine.state().book.invalid.as_ref() {
            return Err(format!(
                "invalid study book, fresh bridge required: {reason}"
            ));
        }
        let applied = elapsed()?;
        let mut events = [0u64; 4];
        if let Some((seq, _, marks)) = &engine.state().public_prints.depth_packet
            && depth_seq != Some(*seq)
        {
            depth_seq = Some(*seq);
            for (kind, _) in marks.iter() {
                if let Some(i @ 2..=5) = kind.ladder_index() {
                    events[i - 2] += 1;
                }
            }
        }
        for [read_ns, now, _] in &frames {
            writeln!(
                tape,
                "{read_ns}\t{now}\t{wall}\t{}\t{}\t{}\t{}",
                events[0], events[1], events[2], events[3]
            )
            .map_err(|e| e.to_string())?;
        }
        snapshot_due = false;
        engine.commit_pending()?;
        let committed = elapsed()?;
        let previous = lifecycle.study_status().hawkes_parameter_installs;
        lifecycle.tick(&mut engine, &mut session, now)?;
        engine.commit_pending()?;
        if let (Some(p),Some((px,tx)))=(&mut probe,tick_origin) {
            p.record(engine.state(),px,tx,&elapsed)?;
        }
        let done = elapsed()?;
        let state = engine.state();
        // Quotes leave the L2 book alone: it is the same after each of them.
        let bid = state.book.bids.last_key_value().ok_or("empty bid")?.0;
        let ask = state.book.asks.first_key_value().ok_or("empty ask")?.0;
        let covered = u8::from(state.has_current_depth_coverage());
        for [_, now, decoded] in &frames {
            writeln!(stage, "{now} {decoded} {applied} {committed} {done} {} {bid} {ask} {covered}", state.book.sequence)
                .map_err(|e| e.to_string())?;
        }
        if previous != lifecycle.study_status().hawkes_parameter_installs
            || last_report.elapsed() >= crate::model_lifecycle::STUDY_REPORT_INTERVAL
        {
            lifecycle.publish_status();
            report(&mut engine, &lifecycle, &mut out)?;
            last_report = Instant::now();
        }
    }
    if let Some(p)=&mut probe {p.finish()?;}
    stage.flush().map_err(|e| e.to_string())?;
    tape.flush().map_err(|e| e.to_string())?;
    if let Some(w) = &mut trace {
        w.flush().map_err(|e| e.to_string())?;
    }
    // The installed service law is a public input to the action scorer.
    // Freeze once outside the measured loop, never synthesize missing clocks.
    let file=std::fs::File::create_new(output.join("service.json")).map_err(|e|e.to_string())?;
    let mut frozen=std::io::BufWriter::new(file);
    let service=engine.state().model.as_ref().and_then(|m|m.execution.service.as_ref());
    serde_json::to_writer(&mut frozen,&service).map_err(|e|e.to_string())?;
    frozen.flush().map_err(|e|e.to_string())?;
    lifecycle.publish_status();
    report(&mut engine, &lifecycle, &mut out)?;
    let expected=engine.wal_sequence().checked_sub(first_cut).ok_or("study sequence regression")?;
    drop(engine);
    if let Some(capture)=capture {
        let records=capture.join().map_err(|_|"cut recorder panicked")??;
        if records!=expected {return Err("incomplete public cut tape".into());}
    }
    Ok(())
}

/// Recording clones every committed event inside the measured commit path:
/// only a requested tape pays for it. A relative path is in the study directory.
fn cut_tape(output: &Path, requested: Option<std::ffi::OsString>) -> Option<PathBuf> {
    requested.filter(|path| !path.is_empty()).map(|path| output.join(path))
}

#[test]
fn cuts_are_recorded_only_on_request() {
    let output = Path::new("/study");
    assert_eq!(cut_tape(output, None), None);
    assert_eq!(cut_tape(output, Some("".into())), None);
    assert_eq!(cut_tape(output, Some("cuts.jsonl.gz".into())), Some("/study/cuts.jsonl.gz".into()));
    assert_eq!(cut_tape(output, Some("/tape/cuts.gz".into())), Some("/tape/cuts.gz".into()));
}
