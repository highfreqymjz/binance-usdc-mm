//! Single-writer evidence service with bounded stream workers and durable raw input.
//! Runs observation/recovery ingress; it never synthesizes model or account permits.
use crate::{
    Result,
    execution::Binding,
    observation_bridge::SupportDomain,
    session::Session,
    stream::{self, Record},
};
use mm_core::{
    engine::{Config, Engine, Event},
    journal::Journal,
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self},
    },
    time::{Duration, Instant},
};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    #[serde(default)]
    pub model_release: Option<crate::observation_bridge::ModelRelease>,
    #[serde(default = "default_wal_bytes")]
    pub maximum_core_wal_bytes: u64,
    #[serde(default = "default_wal_bytes")]
    pub maximum_evidence_wal_bytes: u64,
    #[serde(default)]
    pub control_socket: Option<PathBuf>,
    #[serde(default)]
    pub execution: Option<crate::driver::Config>,
    /// Discardable diagnostics log; never read back, never part of recovery.
    #[serde(default)]
    pub runlog: Option<crate::runlog::Config>,
    pub binding: Binding,
    pub core: Config,
    pub core_wal: PathBuf,
    pub evidence_wal: PathBuf,
    pub stop_file: PathBuf,
    pub queue_capacity: usize,
    pub maximum_record_bytes: usize,
    pub timeout_ms: u64,
    pub reconnects: u32,
    pub private: bool,
}
fn default_wal_bytes() -> u64 {
    1 << 30
}
#[derive(Serialize, Deserialize)]
enum Evidence {
    Initialize { binding_hash: String },
    Input(Record),
    Fault { private: bool, reason: String },
    Stopped { clean: bool },
}
#[derive(Serialize)]
pub struct Report {
    pub clean_shutdown: bool,
    pub records: u64,
    pub failures: u64,
    pub core_sequence: u64,
    pub position: i64,
    pub halted: Vec<String>,
}
impl ConfigFile {
    pub fn validate(&self) -> Result<()> {
        self.binding.validate()?;
        if mm_core::joint::controller::fingerprint(&self.core.contract)?
            != mm_core::joint::controller::fingerprint(&self.binding.contract)?
            || self.queue_capacity == 0
            || self.maximum_record_bytes == 0
            || self.timeout_ms == 0
            || self.maximum_core_wal_bytes < self.maximum_record_bytes as u64
            || self.maximum_evidence_wal_bytes < self.maximum_record_bytes as u64
            || self.core_wal == self.evidence_wal
            || self.stop_file == self.core_wal
            || self.stop_file == self.evidence_wal
        {
            return Err("invalid service identity/resources/paths".into());
        }
        if let Some(runlog) = &self.runlog {
            runlog.validate()?;
            if [&self.core_wal, &self.evidence_wal, &self.stop_file]
                .iter()
                .any(|p| p.starts_with(&runlog.directory))
            {
                return Err("run log directory must not contain WAL or stop paths".into());
            }
        }
        Ok(())
    }
}
/// Finite duration is useful for smoke tests. None runs until stop_file appears.
pub fn run(config: ConfigFile, resume: bool, duration: Option<Duration>) -> Result<Report> {
    run_claimed(config, resume, duration, None)
}
pub(crate) fn run_claimed(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
) -> Result<Report> {
    run_with(
        config,
        resume,
        duration,
        claimed,
        Arc::new(crate::registry::default_registry()),
    )
}
/// Same service with an injected adapter registry (fixture streams in tests).
pub(crate) fn run_with(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
    registry: Arc<crate::registry::AdapterRegistry>,
) -> Result<Report> {
    use crate::runlog::{Category, Event as Log, Reason, Stage};
    config.validate()?;
    if config.stop_file.exists() {
        return Err("remove existing stop file before starting service".into());
    }
    let mut engine = if resume {
        Engine::resume(&config.core_wal, config.maximum_record_bytes)?
    } else {
        Engine::create(
            &config.core_wal,
            config.core.clone(),
            config.maximum_record_bytes,
        )?
    };
    engine.set_journal_maximum_bytes(config.maximum_core_wal_bytes)?;
    config.binding.bind_engine(&mut engine)?;
    let hash = mm_core::joint::controller::fingerprint(&config.binding)?;
    let mut journal = if resume {
        let mut first = true;
        let journal =
            Journal::resume_with(&config.evidence_wal, config.maximum_record_bytes, |row| {
                if first {
                    let Evidence::Initialize { binding_hash } =
                        serde_json::from_value(row.payload.clone())
                            .map_err(|_| "invalid service evidence header")?
                    else {
                        return Err("missing service evidence header".into());
                    };
                    if binding_hash != hash {
                        return Err("service evidence identity mismatch".into());
                    }
                    first = false;
                }
                Ok(())
            })?;
        if first {
            return Err("empty evidence journal".into());
        }
        journal
    } else {
        let mut j = Journal::create(&config.evidence_wal, config.maximum_record_bytes)?;
        j.append(&Evidence::Initialize { binding_hash: hash })?;
        j
    };
    journal.set_maximum_bytes(config.maximum_evidence_wal_bytes)?;
    // New connections always require new snapshots. An existing trading account
    // remains reconciliation-locked until historical evidence is restored.
    let mut session = Session::new(config.binding.clone(), &engine, SupportDomain::default())?;
    if let Some(release) = config.model_release.clone() {
        session.configure_model(&mut engine, release)?;
    }
    let origin = Instant::now();
    let base_ns = engine
        .state()
        .clock_ns
        .checked_add(1)
        .ok_or("clock overflow")?;
    if config
        .execution
        .as_ref()
        .is_some_and(|e| !config.private || (!e.emergency_only && config.model_release.is_none()))
    {
        return Err("execution requires private evidence and a fixed model release".into());
    }
    let (runlog, runlog_guard) = crate::runlog::open(
        config.runlog.as_ref(),
        origin,
        base_ns,
        &crate::hash(&serde_json::to_vec(&config).unwrap_or_default()),
        &[
            ("resume", i128::from(resume)),
            ("private", i128::from(config.private)),
            ("execution", i128::from(config.execution.is_some())),
        ],
    );
    let mut watch = crate::runlog::Watch::default();
    let mut connections = crate::runlog::Connections::default();
    let mut latency = crate::runlog::Latency::new(
        config
            .runlog
            .as_ref()
            .map_or(u64::MAX, |r| r.latency_window_ms),
    );
    watch.observe(&runlog, engine.state(), base_ns);
    let control = config
        .control_socket
        .as_ref()
        .map(|p| crate::control::Server::bind(p, config.maximum_record_bytes))
        .transpose()?;
    let mut driver = config
        .execution
        .clone()
        .map(|c| {
            crate::driver::Driver::with_claim(
                c,
                &config.binding,
                origin,
                base_ns,
                config.timeout_ms,
                config.maximum_record_bytes,
                claimed,
            )
        })
        .transpose()?;
    if let Some(driver) = &mut driver {
        driver.set_runlog(runlog.clone());
    }
    let gate = Arc::new(AtomicBool::new(config.execution.is_none()));
    let (budget_tx, budget_rx) = mpsc::sync_channel(config.queue_capacity);
    let broker = if config.execution.is_some() {
        Some(crate::broker::Broker::new(
            budget_tx,
            Duration::from_millis(config.timeout_ms),
        ))
    } else {
        None
    };
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::sync_channel(config.queue_capacity);
    let mut workers = Vec::new();
    let restart_public = Arc::new(AtomicBool::new(false));
    let restart_private = Arc::new(AtomicBool::new(false));
    for private in [false, true] {
        if private && !config.private {
            continue;
        }
        let tx = tx.clone();
        let registry = registry.clone();
        let options = stream::Options {
            broker: broker.clone(),
            gate: Some(gate.clone()),
            venue: config.binding.venue,
            environment: config.binding.environment,
            symbol: config.binding.contract.identity.instrument.clone(),
            timeout_ms: config.timeout_ms,
            maximum_bytes: config.maximum_record_bytes,
            duration,
            reconnects: config.reconnects,
            private,
            origin,
            base_ns,
            restart: if private {
                restart_private.clone()
            } else {
                restart_public.clone()
            },
            stop: stop.clone(),
        };
        workers.push(std::thread::spawn(move || {
            let result = registry
                .get(options.venue.name())
                .ok_or("venue adapter not registered".into())
                .and_then(|adapter| {
                    adapter.run_stream(options, &mut |r| {
                        tx.try_send(Ok(r)).map_err(|_| {
                            "evidence queue full or consumer closed; reconnect required".into()
                        })
                    })
                });
            if let Err(reason) = result {
                let _ = tx.send(Err((private, reason)));
            }
        }));
    }
    drop(tx);
    let mut records = 0u64;
    let mut failures = 0u64;
    let mut shutdown_deadline = None;
    let mut clean_shutdown = false;
    let mut shutdown_started_ns = None;
    let mut buffered = None;
    let result = (|| -> Result<()> {
        loop {
            if shutdown_deadline.is_none()
                && (config.stop_file.exists() || duration.is_some_and(|d| origin.elapsed() >= d))
            {
                shutdown_started_ns = Some(
                    base_ns
                        .checked_add(
                            u64::try_from(origin.elapsed().as_nanos())
                                .map_err(|_| "shutdown clock overflow")?,
                        )
                        .ok_or("shutdown clock overflow")?,
                );
                engine.apply(Event::Trip {
                    reason: "shutdown_requested".into(),
                })?;
                if let Some(driver) = &mut driver {
                    driver.begin_shutdown(&mut engine)?;
                }
                shutdown_deadline = Some(
                    Instant::now()
                        .checked_add(Duration::from_millis(
                            config
                                .execution
                                .as_ref()
                                .map_or(config.timeout_ms, |e| e.recovery.maximum_cycle_ms),
                        ))
                        .ok_or("shutdown deadline overflow")?,
                );
            }
            if let Some(deadline) = shutdown_deadline {
                clean_shutdown = shutdown_is_clean(
                    engine.state(),
                    shutdown_started_ns.unwrap_or(u64::MAX),
                    config.execution.is_some(),
                    driver.as_ref().is_none_or(|d| d.quiescent()),
                );
                if clean_shutdown || Instant::now() >= deadline {
                    break;
                }
            }
            for _ in 0..config.queue_capacity {
                if driver.as_ref().is_some_and(|d| d.mutation_inflight()) {
                    break;
                }
                let Ok(message) = budget_rx.try_recv() else {
                    break;
                };
                if let Some(driver) = &mut driver {
                    match message {
                        crate::broker::Message::Authorize { kind, reply } => {
                            let result = driver.admit_stream(&mut engine, kind);
                            if let Err(sent) = reply.send(result)
                                && let Ok(ticket) = sent.0
                            {
                                driver.finish_stream(&mut engine, ticket.id, None, None, None)?;
                            }
                        }
                        crate::broker::Message::Complete {
                            id,
                            evidence,
                            status,
                            retry_after,
                        } => {
                            driver.finish_stream(&mut engine, id, evidence, status, retry_after)?
                        }
                    }
                }
            }
            let now = base_ns
                .checked_add(
                    u64::try_from(origin.elapsed().as_nanos())
                        .map_err(|_| "service clock overflow")?,
                )
                .ok_or("service clock overflow")?;
            if let Some(control) = &control
                && control.poll(&mut engine, &session, now)?
                && let Some(driver) = &mut driver
            {
                driver.invalidate_pending();
            }
            // Drain a bounded batch of ingress records per turn. The batch is
            // bounded by queue_capacity so a continuously full queue cannot starve
            // the safety/lease driver tick: the driver runs every loop iteration,
            // not only when the ingress queue is empty.
            let mut drained = 0usize;
            while drained < config.queue_capacity {
                let received = match buffered.take().map_or_else(|| rx.try_recv(), Ok) {
                    Ok(record) => record,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => break,
                };
                drained = drained.checked_add(1).ok_or("drain count overflow")?;
                match received {
                    Ok(record) => {
                        if let Some(driver) = &mut driver {
                            driver.invalidate_pending();
                        }
                        if record.venue != config.binding.venue
                            || record.environment != config.binding.environment
                            || record.symbol != config.binding.contract.identity.instrument
                        {
                            return Err("foreign stream record identity".into());
                        }
                        let appended = Instant::now();
                        journal.append(&Evidence::Input(record.clone()))?;
                        latency.record_since(Stage::EvidenceAppend, appended);
                        connections.record(&runlog, &record);
                        records = records.checked_add(1).ok_or("record count overflow")?;
                        let now = base_ns
                            .checked_add(
                                u64::try_from(origin.elapsed().as_nanos())
                                    .map_err(|_| "service clock overflow")?,
                            )
                            .ok_or("service clock overflow")?;
                        latency.record(Stage::IngressLag, now.saturating_sub(record.receive_ns));
                        if let Some(execution) = &config.execution
                            && now.saturating_sub(record.receive_ns)
                                > execution
                                    .recovery
                                    .health_ttl_ms
                                    .checked_mul(1_000_000)
                                    .ok_or("delivery bound overflow")?
                        {
                            let private = record.kind.starts_with("private");
                            session.disconnect(&mut engine, private)?;
                            if let Some(driver) = &mut driver {
                                driver.reset_recovery(&mut engine)?;
                            }
                            if private {
                                restart_private.store(true, Ordering::Relaxed);
                            } else {
                                restart_public.store(true, Ordering::Relaxed);
                            }
                            journal.append(&Evidence::Fault {
                                private,
                                reason: "input delivery deadline exceeded".into(),
                            })?;
                            runlog.emit(
                                Log::new(Category::Connection, Reason::ReconnectDeliveryDeadline)
                                    .stream(private)
                                    .epoch(record.connection.into())
                                    .value("lag_ns", now.saturating_sub(record.receive_ns)),
                            );
                            failures += 1;
                            continue;
                        }
                        if matches!(record.kind.as_str(), "disconnect" | "private_disconnect")
                            && let Some(driver) = &mut driver
                        {
                            driver.reset_recovery(&mut engine)?;
                        }
                        let raw = record.raw.as_deref().map(str::as_bytes);
                        let applying = Instant::now();
                        let applied = match record.kind.as_str() {
                            "private_ready" | "private_heartbeat" => session
                                .transport_at(&mut engine, true, record.receive_ns, now)
                                .map(|_| ()),
                            "public_heartbeat" => session
                                .transport_at(&mut engine, false, record.receive_ns, now)
                                .map(|_| ()),
                            "disconnect" => session.disconnect(&mut engine, false),
                            "private_disconnect" => session.disconnect(&mut engine, true),
                            "public" => {
                                if let Some(raw) = raw {
                                    session
                                        .public_at(&mut engine, raw, record.receive_ns, now)
                                        .map(|_| ())
                                } else {
                                    Ok(())
                                }
                            }
                            "canonical" => {
                                let frame: mm_core::input::Frame =
                                    serde_json::from_value(record.payload.clone())
                                        .map_err(|_| "invalid canonical stream frame")?;
                                if frame.receive_ns != record.receive_ns {
                                    return Err("canonical stream receive clock mismatch".into());
                                }
                                session.canonical(&mut engine, frame, now).map(|_| ())
                            }
                            "private" => {
                                if let Some(raw) = raw {
                                    session
                                        .private_at(&mut engine, raw, record.receive_ns, now)
                                        .map(|_| ())
                                } else {
                                    Err("private raw evidence missing".into())
                                }
                            }
                            _ => Err("unknown stream record kind".into()),
                        };
                        latency.record_since(Stage::SessionApply, applying);
                        if record.kind == "public" {
                            let book_invalid = engine
                                .state()
                                .system_health
                                .as_ref()
                                .is_none_or(|h| !h.book.is_usable(now))
                                || engine.state().book.invalid.is_some();
                            if book_invalid && !restart_public.swap(true, Ordering::Relaxed) {
                                runlog.emit(
                                    Log::new(Category::Connection, Reason::ReconnectBookInvalid)
                                        .stream(false)
                                        .epoch(record.connection.into())
                                        .detail(
                                            engine
                                                .state()
                                                .book
                                                .invalid
                                                .as_deref()
                                                .unwrap_or("book feed not usable"),
                                        ),
                                );
                            }
                        }
                        if let Err(reason) = applied {
                            let private = record.kind.starts_with("private");
                            runlog.emit(
                                Log::new(Category::Connection, Reason::ApplyFailed)
                                    .stream(private)
                                    .epoch(record.connection.into())
                                    .detail(&reason),
                            );
                            if record.kind == "private" {
                                restart_private.store(true, Ordering::Relaxed);
                                runlog.emit(
                                    Log::new(
                                        Category::Connection,
                                        Reason::ReconnectPrivateApplyFailed,
                                    )
                                    .stream(true)
                                    .epoch(record.connection.into()),
                                );
                            }
                            failures += 1;
                            journal.append(&Evidence::Fault {
                                private: record.kind.starts_with("private"),
                                reason,
                            })?;
                        }
                    }
                    Err((private, reason)) => {
                        runlog.emit(
                            Log::new(Category::Connection, Reason::StreamWorkerExhausted)
                                .stream(private)
                                .detail(&reason),
                        );
                        session.disconnect(&mut engine, private)?;
                        journal.append(&Evidence::Fault { private, reason })?;
                        failures += 1;
                        return Err(
                            "stream worker exhausted; service remains recovery-locked".into()
                        );
                    }
                }
            }
            let now = base_ns
                .checked_add(
                    u64::try_from(origin.elapsed().as_nanos())
                        .map_err(|_| "reactor clock overflow")?,
                )
                .ok_or("reactor clock overflow")?;
            let no_backlog = drained < config.queue_capacity;
            if no_backlog
                && shutdown_deadline.is_none()
                && !config.execution.as_ref().is_some_and(|e| e.emergency_only)
            {
                session.tick_model(&mut engine, now)?;
            }
            // Safety, leases, deadman, recovery and timeouts are served every
            // loop iteration under bounded ingress; they do not wait for a quiet
            // market or an empty ingress queue.
            let ticking = Instant::now();
            let tick = driver
                .as_mut()
                .map(|d| d.tick_with_ingress(&mut engine, &mut session, no_backlog));
            if tick.is_some() {
                latency.record_since(Stage::DriverTick, ticking);
            }
            if let Some(Ok(step)) = &tick {
                crate::runlog::note_step(&runlog, step, engine.state());
            }
            if let Some(Err(reason)) = tick {
                runlog.emit(
                    Log::new(Category::Trip, Reason::HaltDriverFailure)
                        .wal_seq(engine.state().sequence)
                        .detail(&reason),
                );
                engine.apply(Event::Trip {
                    reason: "driver_failure".into(),
                })?;
                journal.append(&Evidence::Fault {
                    private: true,
                    reason,
                })?;
                failures += 1;
                return Err("scheduler driver lost authority or failed; service stopped".into());
            }
            if driver.as_ref().is_some_and(|d| d.bootstrapped()) {
                gate.store(true, Ordering::Relaxed);
            }
            watch.observe(&runlog, engine.state(), now);
            latency.flush_if_due(&runlog);
            if drained == 0 {
                // A short bounded park avoids an unbounded idle spin while
                // preserving deadline turns and waking immediately on evidence.
                match rx.recv_timeout(Duration::from_micros(100)) {
                    Ok(record) => buffered = Some(record),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    drop(budget_rx);
    drop(rx);
    let report = (|| -> Result<Report> {
        for worker in workers {
            if worker.join().is_err() {
                return Err("stream worker panicked".into());
            }
        }
        engine.apply(Event::BookInvalid {
            reason: "service_stopped".into(),
        })?;
        if config.private {
            engine.apply(Event::Trip {
                reason: "private_connection_lost".into(),
            })?;
        }
        watch.observe(&runlog, engine.state(), engine.state().clock_ns);
        result?;
        journal.append(&Evidence::Stopped {
            clean: clean_shutdown,
        })?;
        Ok(Report {
            clean_shutdown,
            records,
            failures,
            core_sequence: engine.state().sequence,
            position: engine.state().ledger.position,
            halted: engine.state().halted.iter().cloned().collect(),
        })
    })();
    latency.flush(&runlog);
    watch.observe(&runlog, engine.state(), engine.state().clock_ns);
    crate::runlog::exit(
        &runlog,
        runlog_guard,
        report
            .as_ref()
            .map(|r| r.clean_shutdown)
            .map_err(String::as_str),
        engine.state(),
    );
    report
}
pub fn load(path: &Path, maximum_bytes: usize) -> Result<ConfigFile> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(maximum_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > maximum_bytes {
        return Err("service config exceeds byte bound".into());
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

/// A clean stop requires facts, not elapsed time or a successful cancel HTTP.
pub fn shutdown_is_flat(state: &mm_core::engine::State) -> bool {
    state.ledger.position == 0
        && state.orders.values().all(|o| o.order.terminal)
        && state.commands.values().all(|c| {
            !matches!(
                c.status,
                mm_core::engine::CommandStatus::Prepared
                    | mm_core::engine::CommandStatus::Waiting
                    | mm_core::engine::CommandStatus::Attempted
                    | mm_core::engine::CommandStatus::Unknown
            )
        })
}

/// Cash/order evidence after the shutdown request is required for a funded
/// clean stop. A flat local ledger alone cannot prove the venue has no orders.
pub fn shutdown_is_clean(
    state: &mm_core::engine::State,
    started_ns: u64,
    funded: bool,
    workers_quiescent: bool,
) -> bool {
    shutdown_is_flat(state)
        && state.ledger.missing_fees() == 0
        && workers_quiescent
        && (!funded
            || state
                .recovery
                .as_ref()
                .is_some_and(|r| r.issues.is_empty() && r.completed_ns >= started_ns))
}

#[cfg(test)]
mod shutdown_tests {
    #[test]
    fn funded_shutdown_requires_fresh_complete_account_evidence_and_no_worker() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/kraken-service.json")).unwrap();
        let config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let mut state = mm_core::engine::State::new(config).unwrap();
        assert!(super::shutdown_is_flat(&state));
        assert!(!super::shutdown_is_clean(&state, 10, true, true));
        state.recovery = Some(mm_core::recovery::Report {
            snapshot_hash: "a".repeat(64),
            completed_ns: 9,
            issues: vec![],
        });
        assert!(!super::shutdown_is_clean(&state, 10, true, true));
        state.recovery.as_mut().unwrap().completed_ns = 10;
        assert!(super::shutdown_is_clean(&state, 10, true, true));
        assert!(!super::shutdown_is_clean(&state, 10, true, false));
        state
            .recovery
            .as_mut()
            .unwrap()
            .issues
            .push("missing_order".into());
        assert!(!super::shutdown_is_clean(&state, 10, true, true));
    }
}
