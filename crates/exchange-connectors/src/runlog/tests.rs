use super::*;

fn files(dir: &Path, prefix: &str, suffix: &str) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix) && n.ends_with(suffix))
        })
        .collect();
    out.sort();
    out
}
fn lines(dir: &Path) -> Vec<Entry> {
    files(dir, "runlog-", ".ndjson")
        .iter()
        .flat_map(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<Entry>(l).unwrap())
                .collect::<Vec<_>>()
        })
        .collect()
}
fn meta() -> Meta {
    Meta {
        version: "test",
        config_hash: "0".repeat(64),
        pid: std::process::id(),
    }
}

#[test]
fn reason_and_category_codes_are_stable() {
    // Pinned wire names: changing one breaks consumers of old logs.
    let expected = [
        "process_start",
        "process_exit_clean",
        "process_exit_unclean",
        "process_exit_error",
        "connection_ready",
        "ws_heartbeat_timeout",
        "ws_closed",
        "ws_read_failed",
        "ws_write_failed",
        "ws_handshake_failed",
        "ws_connect_failed",
        "subscription_rejected",
        "snapshot_unavailable",
        "protocol_resubscribe",
        "listen_key_failed",
        "transport_other",
        "reconnect_delivery_deadline",
        "reconnect_book_invalid",
        "reconnect_private_apply_failed",
        "stream_worker_exhausted",
        "apply_failed",
        "book_invalid",
        "book_restored",
        "feed_healthy",
        "feed_stale",
        "feed_invalid",
        "feed_missing",
        "gate_open",
        "gate_blocked_halted",
        "gate_blocked_model_fault",
        "gate_blocked_book",
        "gate_blocked_account",
        "gate_blocked_no_strategy",
        "gate_blocked_request_cooldown",
        "command_rejected",
        "command_definitively_rejected",
        "command_unknown",
        "halt_shutdown_requested",
        "halt_driver_failure",
        "halt_private_connection_lost",
        "halt_private_evidence_invalid",
        "halt_private_sequence_unanchored",
        "halt_private_stream_gap",
        "halt_account_refresh_required",
        "halt_watchdog_takeover",
        "halt_reconciliation_required",
        "halt_model_observation_unsupported",
        "halt_mark_loss_limit",
        "halt_other",
        "halt_cleared",
        "emergency_plan_prepared",
        "recovery_started",
        "recovery_completed",
        "recovery_account_changed",
        "recovery_abandoned",
        "recovery_mismatch",
        "latency_ingress_lag",
        "latency_evidence_append",
        "latency_session_apply",
        "latency_driver_tick",
        "runlog_dropped",
        "halt_compliance_halt",
        "halt_wal_budget",
        "halt_risk_budget_exceeded",
        "gate_blocked_model_unavailable",
        "ws_compliance_refused",
        "ws_throttled",
        "egress_refused",
        "reconnect_ingress_overload",
        "private_ingress_overload",
        "halt_public_ingress_overload",
        "halt_reduce_refused_repeatedly",
        "public_stopped_wal_reserve",
        "latency_wal_commit",
        "ingress_batch",
        "latency_book",
        "latency_belief",
        "latency_qvi",
        "latency_proposal",
        "latency_admit",
        "latency_durable",
        "latency_send",
        "latency_ack",
        "latency_private",
        "latency_reconciled",
        "core_checkpoint",
        "core_checkpoint_failed",
        "resume_checkpoint",
        "checkpoint_rejected",
        "archive_pruned",
        "archive_prune_failed",
        "decision_shadow_evaluated",
        "action_economic_wait",
        "action_model_unavailable",
        "action_out_of_domain",
        "action_authorization_denied",
        "action_protective_required",
        "stop_exit_settled",
        "stop_exit_timed_out",
        "stop_exit_failed",
        "checkpoint_quarantined",
        "checkpoint_temporary_removed",
        "archive_already_archived",
        "archive_name_conflict",
        "resume_after_clean_stop",
        "resume_after_unclean_stop",
        "clock_jump",
        "archive_prune_withheld",
        "archive_compressed",
        "archive_compress_failed",
        "connection_rotated",
        "request_cooldown_cleared",
        "server_clock_out_of_bounds",
        "server_clock_check_failed",
        "halt_server_clock_offset",
        "fee_schedule_expired",
        "deadman_renewal_lost",
        "operator_halt_cleared",
        "latency_receive_to_decode",
        "latency_receive_to_book",
        "latency_receive_to_observe",
        "latency_receive_to_belief",
        "latency_receive_to_qvi",
        "latency_receive_to_proposal",
        "latency_receive_to_admit",
        "latency_receive_to_durable",
        "latency_receive_to_send",
        "latency_receive_to_ack",
        "latency_receive_to_private",
        "latency_receive_to_reconciled",
        "operational_rates",
    ];
    let table: Vec<&str> = REASON_CODES.iter().map(|(_, c)| *c).collect();
    assert_eq!(table, expected);
    for (reason, code) in REASON_CODES {
        assert_eq!(
            serde_json::to_string(reason).unwrap(),
            format!("\"{code}\"")
        );
        assert_eq!(reason.code(), *code);
        let back: Reason = serde_json::from_str(&format!("\"{code}\"")).unwrap();
        assert_eq!(back, *reason);
    }
    let categories = [
        (Category::Process, "process"),
        (Category::Connection, "connection"),
        (Category::Book, "book"),
        (Category::Feed, "feed"),
        (Category::Gate, "gate"),
        (Category::Command, "command"),
        (Category::Trip, "trip"),
        (Category::Emergency, "emergency"),
        (Category::Recovery, "recovery"),
        (Category::Latency, "latency"),
        (Category::Runlog, "runlog"),
        (Category::Wal, "wal"),
    ];
    for (c, code) in categories {
        assert_eq!(serde_json::to_string(&c).unwrap(), format!("\"{code}\""));
    }
}

#[test]
fn worker_disconnect_and_halt_reasons_map_to_codes() {
    // Reason strings produced by stream.rs / network.rs.
    for (text, code) in [
        ("websocket heartbeat timeout", Reason::WsHeartbeatTimeout),
        ("websocket closed", Reason::WsClosed),
        ("websocket read failed", Reason::WsReadFailed),
        ("websocket flush failed", Reason::WsWriteFailed),
        ("websocket ping failed", Reason::WsWriteFailed),
        ("pong write failed", Reason::WsWriteFailed),
        (
            "pending socket write deadline exceeded",
            Reason::WsWriteFailed,
        ),
        ("websocket handshake failed", Reason::WsHandshakeFailed),
        (
            "private subscription rejected",
            Reason::SubscriptionRejected,
        ),
        (
            "subscription expired or rejected",
            Reason::SubscriptionRejected,
        ),
        ("Binance snapshot unavailable", Reason::SnapshotUnavailable),
        ("Binance book snapshot timeout", Reason::SnapshotUnavailable),
        (
            "public subscription withdrawn",
            Reason::SubscriptionRejected,
        ),
        (
            "protocol recovery requested; fresh subscription required",
            Reason::ProtocolResubscribe,
        ),
        ("listen-key HTTP 400", Reason::ListenKeyFailed),
        (
            crate::stream::BINANCE_CONNECTION_LIFETIME_REASON,
            Reason::ConnectionRotated,
        ),
        ("something new", Reason::TransportOther),
    ] {
        assert_eq!(Reason::from_disconnect(text), code, "{text}");
    }
    assert_eq!(
        Reason::from_halt("private_connection_lost"),
        Reason::HaltPrivateConnectionLost
    );
    assert_eq!(
        Reason::from_halt("shutdown_requested"),
        Reason::HaltShutdownRequested
    );
    assert_eq!(Reason::from_halt("operator says so"), Reason::HaltOther);
}

// Integration: the halts and refusals added by the egress, journal and
// safe-exit branches have their own codes instead of `halt_other`, and the
// typed ConnectError texts are not mistaken for a generic handshake failure.
#[test]
fn integrated_halts_and_egress_refusals_have_codes() {
    use crate::network::ConnectError;
    assert_eq!(
        Reason::from_halt("compliance_halt"),
        Reason::HaltComplianceHalt
    );
    assert_eq!(
        Reason::from_halt(mm_core::engine::WAL_BUDGET_HALT),
        Reason::HaltWalBudget
    );
    assert_eq!(
        Reason::from_halt("risk_budget_exceeded"),
        Reason::HaltRiskBudgetExceeded
    );
    for (status, code) in [
        (451, Reason::WsComplianceRefused),
        (403, Reason::WsComplianceRefused),
        (429, Reason::WsThrottled),
        (418, Reason::WsThrottled),
        (500, Reason::WsHandshakeFailed),
    ] {
        let text = ConnectError::from_handshake_status(status, None).to_string();
        assert_eq!(Reason::from_disconnect(&text), code, "{text}");
    }
    // Texts produced by network::reject_proxy_environment and halt_file_refusal.
    for refusal in [
        "environment proxy HTTPS_PROXY is set; refusing to start: exchange egress must be direct. Unset it and restart",
        "compliance halt file x is present (sha256 y); refusing all network I/O.",
    ] {
        let code = Reason::from_disconnect(refusal);
        assert!(
            matches!(code, Reason::EgressRefused | Reason::WsComplianceRefused),
            "{refusal}"
        );
    }
}

#[test]
fn redaction_masks_secrets_and_account_ids() {
    let secret = "Zm9vYmFyYmF6cXV4MTIzNDU2Nzg5MGFiY2RlZg==";
    let cases = [
        format!("apiKey={secret}&x=1"),
        format!("{{\"signature\":\"{secret}\"}}"),
        "Authorization: Bearer abcdefghijklmnop".to_string(),
        "APIKey: shortkey".to_string(),
        "GET /private/ws/pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1".into(),
        "account 6f1d1d0c-3b2a-4c8e-9a51-2b7a6c1e9f00 missing".into(),
        "account id: 123456789012 rejected".into(),
        "secret=hunter2".into(),
        "Bearer abcdefghijklmnop".into(),
        "account id: 1234567 rejected".into(),
        "X-MBX-APIKEY: shortkey".into(),
    ];
    for text in &cases {
        let out = redact(text);
        assert!(out.contains(REDACTED), "{text} -> {out}");
        for leak in [
            secret,
            "abcdefghijklmnop",
            "shortkey",
            "pqia91ma19a5s61cv6a81va65",
            "6f1d1d0c",
            "123456789012",
            "hunter2",
            "1234567",
        ] {
            assert!(!out.contains(leak), "{text} -> {out}");
        }
    }
    // Ordinary diagnostic text survives.
    for text in [
        "websocket heartbeat timeout",
        "model_observation_unsupported",
        "listen-key HTTP 451",
        "input delivery deadline exceeded",
    ] {
        assert_eq!(redact(text), text);
    }
    let long = "x ".repeat(500);
    assert!(redact(&long).chars().count() <= MAXIMUM_DETAIL_CHARS + 1);
    assert!(!redact("a\nb\u{1b}c").contains(['\n', '\u{1b}']));
    // Builders always go through the same entry.
    assert_eq!(
        Event::new(Category::Process, Reason::ApplyFailed)
            .detail("token=abc")
            .detail
            .as_deref(),
        Some("token=<redacted>")
    );
    assert!(
        Event::new(Category::Process, Reason::ProcessStart)
            .hash("not a hash")
            .hash
            .is_none()
    );
}

#[test]
fn full_queue_never_blocks_and_counts_drops() {
    // No writer drains this channel: every emit past capacity must drop.
    let (tx, _rx) = mpsc::sync_channel(2);
    let log = RunLog {
        inner: Some((
            tx,
            Arc::new(Shared {
                seq: AtomicU64::new(0),
                dropped: AtomicU64::new(0),
                persistence_errors: AtomicU64::new(0),
                overflow: Mutex::new(Vec::new()),
                origin: Instant::now(),
                base_ns: 1,
            }),
        )),
    };
    let started = Instant::now();
    for _ in 0..10_000 {
        log.emit(Event::new(Category::Book, Reason::BookInvalid).detail("gap"));
    }
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(log.dropped(), 9_998);
    // Incidents fall back to a small overflow list, then drop.
    for _ in 0..6 {
        log.incident(Reason::HaltOther, None, Summary::default());
    }
    let (_, shared) = log.inner.as_ref().unwrap();
    assert_eq!(shared.overflow.lock().unwrap().len(), 4);
    assert_eq!(log.dropped(), 10_000);
    // A disabled log is inert.
    RunLog::disabled().emit(Event::new(Category::Book, Reason::BookInvalid));
    assert_eq!(RunLog::disabled().dropped(), 0);
}

#[test]
fn files_rotate_by_size_and_age_under_total_cap() {
    let t = tempfile::tempdir().unwrap();
    let mut config = Config::new(t.path().join("log"));
    config.maximum_file_bytes = 1_024;
    config.maximum_total_bytes = 3_072;
    assert!({
        let mut tiny = config.clone();
        tiny.maximum_file_bytes = 100;
        tiny.validate().is_err()
    });
    let (log, guard) = start(&config, Instant::now(), 7, meta()).unwrap();
    for i in 0..400u64 {
        log.emit(
            Event::new(Category::Latency, Reason::LatencyIngressLag)
                .value("i", i)
                .detail("padding padding padding"),
        );
    }
    let stats = guard.finish(Duration::from_secs(5)).unwrap();
    assert_eq!(stats.written, 400);
    assert!(stats.files > 3);
    let names = files(&config.directory, "runlog-", ".ndjson");
    let sizes: Vec<u64> = names
        .iter()
        .map(|p| std::fs::metadata(p).unwrap().len())
        .collect();
    assert!(
        sizes.iter().all(|s| *s <= config.maximum_file_bytes),
        "{sizes:?}"
    );
    assert!(
        sizes.iter().sum::<u64>() <= config.maximum_total_bytes,
        "{sizes:?}"
    );
    // Oldest files go first; the newest record survives.
    let kept = lines(&config.directory);
    assert_eq!(kept.last().unwrap().values["i"], 399);
    assert!(kept.first().unwrap().values["i"] > 0);
    assert!(kept.iter().all(|e| e.mono_ns >= 7 && e.wall_ms > 0));

    let mut config = Config::new(t.path().join("age"));
    config.maximum_file_age_ms = 1;
    let (log, guard) = start(&config, Instant::now(), 0, meta()).unwrap();
    log.emit(Event::new(Category::Book, Reason::BookInvalid));
    std::thread::sleep(Duration::from_millis(300));
    log.emit(Event::new(Category::Book, Reason::BookRestored));
    guard.finish(Duration::from_secs(5)).unwrap();
    assert_eq!(files(&config.directory, "runlog-", ".ndjson").len(), 2);
}

#[test]
fn incident_is_atomic_with_ring_window_and_summary() {
    let t = tempfile::tempdir().unwrap();
    let mut config = Config::new(t.path().join("log"));
    config.maximum_incident_records = 3;
    config.maximum_incident_files = 2;
    let (log, guard) = start(&config, Instant::now(), 0, meta()).unwrap();
    for i in 0..5u64 {
        log.emit(Event::new(Category::Connection, Reason::WsClosed).epoch(i));
    }
    let summary = Summary {
        wal_sequence: 9,
        halted: vec!["private_connection_lost".into()],
        ..Summary::default()
    };
    log.incident(
        Reason::HaltPrivateConnectionLost,
        Some("apiKey=SECRETSECRET"),
        summary.clone(),
    );
    // Same trigger again at once: coalesced, not a second file.
    log.incident(Reason::HaltPrivateConnectionLost, None, summary.clone());
    log.incident(Reason::RecoveryMismatch, None, summary.clone());
    log.incident(Reason::ProcessExitError, None, summary.clone());
    guard.finish(Duration::from_secs(5)).unwrap();
    assert!(files(&config.directory, ".", ".tmp").is_empty());
    let incidents = files(&config.directory, "incident-", ".json");
    assert_eq!(
        incidents.len(),
        2,
        "unresolved evidence is preserved at capacity"
    );
    assert_eq!(log.persistence_errors(), 1);
    let first: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&incidents[0]).unwrap()).unwrap();
    assert_eq!(first["trigger"], "halt_private_connection_lost");
    let last: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&incidents[1]).unwrap()).unwrap();
    assert_eq!(last["trigger"], "recovery_mismatch");
    assert_eq!(last["suppressed_incidents"], 1);
    assert_eq!(last["summary"]["wal_sequence"], 9);
    assert_eq!(last["config_hash"], "0".repeat(64));
    let epochs: Vec<u64> = last["records"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["epoch"].as_u64().unwrap())
        .collect();
    assert_eq!(epochs, [2, 3, 4], "ring keeps the most recent records");

    // Incident details are redacted on every run.
    let (log, guard) = start(&Config::new(t.path().join("r")), Instant::now(), 0, meta()).unwrap();
    log.incident(
        Reason::HaltOther,
        Some("apiKey=SECRETSECRET"),
        Summary::default(),
    );
    guard.finish(Duration::from_secs(5)).unwrap();
    let body =
        std::fs::read_to_string(&files(&t.path().join("r"), "incident-", ".json")[0]).unwrap();
    assert!(!body.contains("SECRETSECRET") && body.contains(REDACTED));
}

#[test]
fn latency_windows_report_stage_quantiles() {
    let mut h = Histogram::default();
    for ns in [1_000u64, 2_000, 3_000, 1_000_000] {
        h.record(ns);
    }
    assert_eq!(h.count, 4);
    assert_eq!(h.max, 1_000_000);
    assert!(h.quantile(500) >= 2_000 && h.quantile(500) < 4_096);
    assert_eq!(h.quantile(999), 1_000_000);
    let t = tempfile::tempdir().unwrap();
    let config = Config::new(t.path().to_path_buf());
    let (log, guard) = start(&config, Instant::now(), 0, meta()).unwrap();
    let mut latency = Latency::new(10_000);
    latency.record(Stage::EvidenceAppend, 5_000);
    latency.flush(&log);
    latency.flush(&log); // empty window emits no stage samples
    guard.finish(Duration::from_secs(5)).unwrap();
    let kept: Vec<_> = lines(t.path())
        .into_iter()
        .filter(|entry| entry.reason != Reason::OperationalRates)
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(kept[0].reason, Reason::LatencyEvidenceAppend);
    assert_eq!(kept[0].values["count"], 1);
    assert_eq!(kept[0].values["max_ns"], 5_000);
    assert_eq!(kept[0].values["p95_ns"], 5_000);
    assert_eq!(kept[0].values["quantiles_are_bucket_upper_bounds"], 1);
}

/// Live soak 2: a public overload was shed while every processed record had
/// waited under 1 s, so neither the ingress queue depth nor the WAL commit
/// (the only blocking step of the loop) was visible. The drained batch size
/// per loop turn bounds the queue depth from below; commits are timed.
#[test]
fn latency_windows_report_ingress_batches_and_wal_commits() {
    let t = tempfile::tempdir().unwrap();
    let config = Config::new(t.path().to_path_buf());
    let (log, guard) = start(&config, Instant::now(), 0, meta()).unwrap();
    let mut latency = Latency::new(10_000);
    latency.record(Stage::WalCommit, 7_000_000);
    latency.record_batch(0); // idle turns are not batches
    latency.record_batch(3);
    latency.record_batch(4096);
    latency.record_batch(5);
    latency.flush(&log);
    latency.record_batch(0);
    latency.flush(&log); // nothing drained: no batch record
    guard.finish(Duration::from_secs(5)).unwrap();
    let kept: Vec<_> = lines(t.path())
        .into_iter()
        .filter(|entry| entry.reason != Reason::OperationalRates)
        .collect();
    assert_eq!(
        kept.len(),
        2,
        "{:?}",
        kept.iter().map(|e| e.reason).collect::<Vec<_>>()
    );
    let commit = kept
        .iter()
        .find(|e| e.reason == Reason::LatencyWalCommit)
        .unwrap();
    assert_eq!(commit.values["max_ns"], 7_000_000);
    let batch = kept
        .iter()
        .find(|e| e.reason == Reason::IngressBatch)
        .unwrap();
    assert_eq!(batch.category, Category::Latency);
    assert_eq!(batch.values["batches"], 3);
    assert_eq!(batch.values["records"], 4104);
    assert_eq!(batch.values["max"], 4096);
}

/// Fixture stream: the public worker drops one connection and reconnects; the
/// private worker loses its connection. Same daemon path as live adapters.
#[derive(Debug)]
struct Flaky;
impl crate::ExecutionAdapter for Flaky {
    fn key(&self) -> &str {
        "binance"
    }
    fn run_stream(
        &self,
        options: crate::stream::Options,
        callback: &mut dyn FnMut(crate::stream::Record) -> crate::Result<()>,
    ) -> crate::Result<()> {
        let record = |connection: u32, kind: &str, reason: &str| crate::stream::Record {
            venue: options.venue,
            environment: options.environment,
            symbol: options.symbol.clone(),
            connection,
            receive_ns: options.base_ns,
            wall_time_ns: None,
            kind: kind.into(),
            payload: serde_json::json!({ "reason": reason }),
            raw: None,
            authority: None,
        };
        if options.private {
            callback(record(0, "private_disconnect", "websocket closed"))
        } else {
            callback(record(0, "disconnect", "websocket heartbeat timeout"))?;
            callback(record(1, "public_heartbeat", ""))
        }
    }
    fn prepare(
        &self,
        _: &crate::execution::Binding,
        _: &mm_core::engine::State,
        _: &mm_core::joint::control::Command,
    ) -> crate::Result<crate::execution::WireRequest> {
        Err("fixture".into())
    }
    fn query_request(
        &self,
        _: &crate::execution::Binding,
        _: &crate::rest::Client,
        _: crate::rest::Query,
        _: Option<&str>,
    ) -> crate::Result<(crate::execution::WireRequest, bool)> {
        Err("fixture".into())
    }
    fn capabilities(
        &self,
        _: &crate::execution::Binding,
    ) -> crate::Result<mm_core::contracts::Capabilities> {
        Err("fixture".into())
    }
}

#[test]
fn daemon_reconnect_and_trip_produce_reason_coded_records() {
    let mut v: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    let t = tempfile::tempdir().unwrap();
    let logs = t.path().join("runlog");
    v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
    v["private"] = true.into();
    v["runlog"] = serde_json::json!({ "directory": logs });
    let config: crate::daemon::ConfigFile = serde_json::from_value(v).unwrap();
    let mut registry = crate::registry::AdapterRegistry::new();
    registry.register("binance".into(), Box::new(Flaky));
    let report = crate::daemon::run_with(config, false, None, None, Arc::new(registry)).unwrap();
    assert_eq!(report.records, 3);

    let kept = lines(&logs);
    let find = |reason: Reason, stream: &str| {
        kept.iter()
            .find(|e| e.reason == reason && e.stream.as_deref() == Some(stream))
            .unwrap_or_else(|| panic!("{reason:?}/{stream} missing: {kept:?}"))
    };
    let drop = find(Reason::WsHeartbeatTimeout, "public");
    assert_eq!((drop.category, drop.epoch), (Category::Connection, Some(0)));
    let ready = find(Reason::ConnectionReady, "public");
    assert_eq!(ready.epoch, Some(1));
    assert!(ready.seq > drop.seq);
    assert_eq!(find(Reason::WsClosed, "private").epoch, Some(0));
    let trip = kept
        .iter()
        .find(|e| e.reason == Reason::HaltPrivateConnectionLost)
        .expect("private loss trip");
    assert_eq!(trip.category, Category::Trip);
    assert!(trip.wal_seq.is_some());
    assert!(kept.iter().any(|e| e.reason == Reason::BookInvalid));
    assert!(kept.iter().any(|e| e.category == Category::Gate));

    let incidents = files(&logs, "incident-", ".json");
    let triggers: Vec<String> = incidents
        .iter()
        .map(|p| {
            let v: serde_json::Value = serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap();
            v["trigger"].as_str().unwrap().to_owned()
        })
        .collect();
    assert!(
        triggers.iter().any(|t| t == "halt_private_connection_lost"),
        "{triggers:?}"
    );
}

// A recoverable model outage is not a halt; the gate and the incident
// summary still name it, below a latched fault and a halt.
#[test]
fn model_outage_is_a_named_gate_and_in_the_summary() {
    let raw: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    let mut state =
        mm_core::engine::State::new(serde_json::from_value(raw["core"].clone()).unwrap()).unwrap();
    // A fresh state is reconciliation-halted; look past that for this check.
    state.halted.clear();
    state.model_unavailable = Some("restart requires posterior rewarm".into());
    state.model_outages = 2;
    let (gate, why) = gate_of(&state, 0);
    assert_eq!(gate, Reason::GateBlockedModelUnavailable);
    assert_eq!(why, Some("restart requires posterior rewarm"));
    let summary = Summary::of(&state);
    assert_eq!(
        summary.model_unavailable.as_deref(),
        Some("restart requires posterior rewarm")
    );
    assert_eq!(summary.model_outages, 2);
    state.model_fault = Some("latched".into());
    assert_eq!(gate_of(&state, 0).0, Reason::GateBlockedModelFault);
    state.halted.insert(mm_core::engine::WAL_BUDGET_HALT.into());
    assert_eq!(gate_of(&state, 0).0, Reason::GateBlockedHalted);
}

#[test]
fn overload_and_reduce_refusal_halts_have_codes() {
    assert_eq!(
        Reason::from_halt(crate::daemon::PUBLIC_OVERLOAD_HALT),
        Reason::HaltPublicIngressOverload
    );
    assert_eq!(
        Reason::from_halt(mm_core::engine::REDUCE_REFUSED_HALT),
        Reason::HaltReduceRefusedRepeatedly
    );
}

#[test]
fn decision_shadow_diagnostics_are_structured_and_bounded() {
    let accepted = Event::new(Category::Model, Reason::DecisionShadowEvaluated)
        .diagnostic(serde_json::json!({"send_authorized": false, "commands": []}));
    assert_eq!(
        accepted.diagnostic,
        Some(serde_json::json!({"send_authorized": false, "commands": []}))
    );

    let oversized = Event::new(Category::Model, Reason::DecisionShadowEvaluated)
        .diagnostic(serde_json::json!({"payload": "x".repeat(16 * 1024)}));
    assert!(oversized.diagnostic.is_none());

    let wrong_category = Event::new(Category::Book, Reason::DecisionShadowEvaluated)
        .diagnostic(serde_json::json!({"send_authorized": false}));
    assert!(wrong_category.diagnostic.is_none());
}

#[test]
fn debug_expiry_preserves_incident_and_learning_evidence() {
    let t = tempfile::tempdir().unwrap();
    let mut config = Config::new(t.path().join("log"));
    // Existing configurations with long rotation ages must still expire debug.
    config.maximum_file_age_ms = 3_600_000;
    std::fs::create_dir_all(&config.directory).unwrap();
    let old = config.directory.join("runlog-old-000001.ndjson");
    let file = std::fs::File::create(&old).unwrap();
    file.set_times(
        std::fs::FileTimes::new().set_modified(SystemTime::now() - Duration::from_secs(61)),
    )
    .unwrap();
    let incident = config.directory.join("incident-old.json");
    let evidence = config.directory.join("evidence-1-0001.ndjson");
    std::fs::write(&incident, b"incident").unwrap();
    std::fs::write(&evidence, b"learning").unwrap();
    let (log, guard) = start(&config, Instant::now(), 0, meta()).unwrap();
    log.emit(Event::new(Category::Process, Reason::ProcessStart));
    guard.finish(Duration::from_secs(5)).unwrap();
    assert!(!old.exists());
    assert!(incident.exists());
    assert!(evidence.exists());
    assert_eq!(files(&config.directory, "runlog-", ".ndjson").len(), 1);
}

#[test]
fn incident_preserves_available_after_window_and_never_clobbers() {
    let t = tempfile::tempdir().unwrap();
    let config = Config::new(t.path().join("log"));
    let (log, guard) = start(&config, Instant::now(), 0, meta()).unwrap();
    log.incident(Reason::HaltOther, None, Summary::default());
    log.emit(Event::new(Category::Recovery, Reason::RecoveryCompleted).epoch(9));
    guard.finish(Duration::from_secs(5)).unwrap();
    let incident = files(&config.directory, "incident-", ".json").remove(0);
    let body: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&incident).unwrap()).unwrap();
    let after = config
        .directory
        .join(body["after"]["file"].as_str().unwrap());
    let content = std::fs::read_to_string(after).unwrap();
    let records: Vec<serde_json::Value> = content
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(records[0]["reason"], "recovery_completed");
    assert_eq!(
        records.last().unwrap()["status"],
        "process_exit_available_window_only"
    );
    assert_eq!(log.persistence_errors(), 0);
    let saved = std::fs::read(&incident).unwrap();
    assert!(
        write_atomic(
            &config.directory,
            incident.file_name().unwrap().to_str().unwrap(),
            b"replacement"
        )
        .is_err()
    );
    assert_eq!(std::fs::read(incident).unwrap(), saved);
}

#[test]
fn disconnected_incident_writer_latches_persistence_failure() {
    let t = tempfile::tempdir().unwrap();
    let (log, guard) = start(&Config::new(t.path().into()), Instant::now(), 0, meta()).unwrap();
    guard.finish(Duration::from_secs(5)).unwrap();
    log.incident(Reason::HaltOther, None, Summary::default());
    assert_eq!(log.persistence_errors(), 1);
}

#[test]
fn disconnected_debug_writer_latches_incident_unavailability() {
    let t = tempfile::tempdir().unwrap();
    let (log, guard) = start(&Config::new(t.path().into()), Instant::now(), 0, meta()).unwrap();
    guard.finish(Duration::from_secs(5)).unwrap();
    log.emit(Event::new(Category::Process, Reason::ProcessStart));
    assert_eq!(log.persistence_errors(), 1);
    assert_eq!(log.dropped(), 1);
}

#[test]
fn oversize_debug_record_cannot_exceed_segment_cap() {
    let t = tempfile::tempdir().unwrap();
    let mut config = Config::new(t.path().into());
    config.maximum_file_bytes = 1024;
    let (log, guard) = start(&config, Instant::now(), 0, meta()).unwrap();
    log.emit(
        Event::new(Category::Model, Reason::DecisionShadowEvaluated)
            .diagnostic(serde_json::json!({"payload":"x".repeat(2048)})),
    );
    guard.finish(Duration::from_secs(5)).unwrap();
    assert!(log.dropped() > 0);
    assert!(
        files(&config.directory, "runlog-", ".ndjson")
            .iter()
            .all(|p| std::fs::metadata(p).unwrap().len() <= 1024)
    );
}
