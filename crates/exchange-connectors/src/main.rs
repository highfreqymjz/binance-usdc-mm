use clap::{Parser, Subcommand};
use exchange_connectors::{
    Environment, Result, Venue,
    auth::Credentials,
    rest::{Client, Query},
};
use serde::Serialize;
use std::os::unix::net::UnixStream;
use std::{
    io::Write,
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[derive(Parser)]
#[command(about = "Binance USD-M service and operator commands")]
struct Cli {
    #[arg(long, value_enum)]
    venue: Venue,
    #[arg(long, value_enum, default_value = "demo")]
    environment: Environment,
    #[arg(long)]
    symbol: String,
    #[arg(long, default_value_t = 10000)]
    timeout_ms: u64,
    #[arg(long, default_value_t = 4194304)]
    maximum_bytes: usize,
    #[command(subcommand)]
    command: Mode,
}
/// Mirrors `mm_core::journal::TailPolicy`; overrides `wal_tail_policy` in the config.
#[derive(Clone, Copy, clap::ValueEnum)]
enum TailPolicy {
    /// Refuse a WAL whose final record is incomplete.
    Strict,
    /// Quarantine and drop one incomplete final record, then continue.
    RepairTorn,
}
impl From<TailPolicy> for mm_core::journal::TailPolicy {
    fn from(policy: TailPolicy) -> Self {
        match policy {
            TailPolicy::Strict => Self::Strict,
            TailPolicy::RepairTorn => Self::RepairTorn,
        }
    }
}
#[derive(Subcommand)]
enum Mode {
    /// Internal: the service's own model build, run as a separate process.
    /// Reads one job on standard input, writes the staged release file and
    /// answers on standard output. No network, no credentials, no orders.
    #[command(hide = true)]
    ModelBuild,
    /// Follow durable own-order and maturity evidence with a private recovery cursor.
    LearnerEvidence {
        #[arg(long)]
        config: PathBuf,
        #[arg(long, default_value_t = 30)]
        poll_seconds: u64,
    },
    /// Independently fence and recover a failed owner into separate emergency WALs.
    Watchdog {
        #[arg(long)]
        config: PathBuf,
        /// SHA-256 passed by the verified launch authorization; checked before parsing.
        #[arg(long)]
        approved_config_sha256: String,
        #[arg(long)]
        emergency_wal: PathBuf,
        #[arg(long)]
        emergency_evidence: PathBuf,
        #[arg(long, default_value_t = 1000000)]
        maximum_source_records: usize,
        /// Incomplete final record of the primary core WAL: refuse, or fork without it.
        #[arg(long, value_enum)]
        tail_policy: Option<TailPolicy>,
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Submit a bounded typed request to the owner-only service socket.
    Control {
        #[arg(long)]
        socket: PathBuf,
        #[arg(long)]
        input: Option<PathBuf>,
    },
    /// Read-only status query: connect the instance status socket, print the
    /// latest published core status snapshot and exit. The viewer never gains
    /// any control permission.
    Status {
        #[arg(
            long,
            required_unless_present = "state_dir",
            conflicts_with = "state_dir"
        )]
        socket: Option<PathBuf>,
        #[arg(long, required_unless_present = "socket")]
        state_dir: Option<PathBuf>,
        #[arg(long, requires = "state_dir")]
        watch: bool,
    },
    /// Read-only terminal monitor: connect the instance status socket and
    /// refresh the status panel until `q`. Exiting closes only the viewer,
    /// never the trading process.
    Monitor {
        #[arg(long)]
        socket: PathBuf,
        /// The same instance's public-learner.json, for saved recovery evidence.
        #[arg(long)]
        learner_status: Option<PathBuf>,
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
    },
    /// List durable incident snapshots and recent runlog records.
    Incidents {
        #[arg(long)]
        runlog_dir: PathBuf,
    },
    /// Archive one sealed incident in this runlog directory.
    ArchiveIncident {
        #[arg(long)]
        runlog_dir: PathBuf,
        #[arg(long)]
        incident: String,
    },
    /// Real Run: the single-writer public/private evidence and execution
    /// service until stop-file.
    Real {
        #[arg(long)]
        config: PathBuf,
        /// SHA-256 passed by the verified launch authorization; checked before parsing.
        #[arg(long)]
        approved_config_sha256: String,
        #[arg(long)]
        resume: bool,
        /// Incomplete final WAL record on --resume: refuse, or quarantine and drop it.
        #[arg(long, value_enum, requires = "resume")]
        tail_policy: Option<TailPolicy>,
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// No-send decision Shadow on public data or explicitly configured account evidence.
    /// With a ModelRelease it logs QVI candidates, otherwise it collects evidence.
    Shadow {
        /// Validate the exact service configuration and no-send boundary, then exit.
        #[arg(long, conflicts_with_all = ["resume", "seconds"])]
        validate_only: bool,
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        resume: bool,
        #[arg(long, value_enum, requires = "resume")]
        tail_policy: Option<TailPolicy>,
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Public discovery or authenticated read. Secrets come only from environment variables.
    Query {
        #[arg(value_enum)]
        query: Query,
        /// Settlement atom scale for normalizing a signed leverage-bracket response.
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..=18))]
        money_decimals: Option<u8>,
        #[arg(long)]
        client_id: Option<String>,
        /// Inclusive UTC milliseconds for the `funding-history` query.
        #[arg(long)]
        start_time_ms: Option<u64>,
        /// Inclusive UTC milliseconds for the `funding-history` query.
        #[arg(long)]
        end_time_ms: Option<u64>,
        /// Directory checked for, and receiving, compliance_halt.json.
        #[arg(long, default_value = ".")]
        state_dir: PathBuf,
    },
    /// Archive a reviewed compliance_halt.json so the next start is allowed.
    /// Offline; the SHA-256 must match the file being released.
    ClearComplianceHalt {
        #[arg(long)]
        state_dir: PathBuf,
        #[arg(long)]
        sha256: String,
    },
    /// Offline operator release of a persisted rate-limit cooldown, after the
    /// venue limit is known to be lifted. The service must be stopped.
    /// --blocked-until-ms must be the recorded end the service reported;
    /// --note says why the limit is known to be lifted. Refused while
    /// compliance_halt.json exists. Writes a core WAL record, a runlog event
    /// and an alert; sends nothing.
    ClearRequestCooldown {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        blocked_until_ms: u64,
        #[arg(long)]
        note: String,
    },
    /// Offline operator release of `external_algo_order` or `margin_call`
    /// (the halts no reconciliation clears) after checking the account at
    /// the venue. The service must be stopped. --confirm-halt must repeat
    /// --halt; --note says what was checked. Any other halt is refused.
    /// Writes a core WAL record and a runlog event, latches
    /// reconciliation_required; sends nothing.
    ClearOperatorHalt {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        halt: String,
        #[arg(long)]
        confirm_halt: String,
        #[arg(long)]
        note: String,
    },
    /// Check retained WAL frame hashes and stored checkpoint anchors.
    WalVerify {
        #[arg(long)]
        wal: PathBuf,
    },
    /// Offline and read-only: data-quality report of an evidence WAL (in
    /// place, sealed segments and archive/): hash chain, counts, connections
    /// and disconnect reasons, book sequence continuity, snapshots, receive
    /// clock, exchange-minus-receive time, silences and rates per data
    /// category, faults. JSON on stdout, a summary on stderr; exits non-zero
    /// when the chain is damaged.
    EvidenceReport {
        #[arg(long)]
        wal: PathBuf,
    },
    /// Reconcile account trading results across two flat Core WAL cuts.
    OperatingReport {
        #[arg(long)]
        wal: PathBuf,
        #[arg(long)]
        audit_archive: Option<PathBuf>,
        #[arg(long)]
        opening_sequence: u64,
        #[arg(long)]
        closing_sequence: u64,
    },
    /// Copy and authenticate the archived Core WAL prefix while the writer is stopped.
    HandoffCoreAudit {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        audit_archive: PathBuf,
        #[arg(long)]
        release_local_copies: bool,
    },
    /// Compress sealed learning segments while preserving every canonical batch.
    CompactLearning {
        #[arg(long)]
        dir: PathBuf,
    },
    /// Offline WAL write benchmark of the disk under --dir: the service's
    /// journal path (evidence plus core WAL, evidence fsync barrier, group
    /// commit, segment rotation) for --records records, then its files are
    /// removed. Prints a JSON report; exits non-zero below
    /// --require-records-per-s.
    WalBench {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value_t = 100_000)]
        records: u64,
        /// Evidence payload filler bytes (265: frames of about 443 bytes, the
        /// mean of recorded Binance evidence).
        #[arg(long, default_value_t = 265)]
        record_bytes: usize,
        #[arg(long, default_value_t = 3)]
        core_records_per_record: u32,
        /// Core payload filler bytes (0: frames of about 185 bytes; live
        /// Binance core frames average 177).
        #[arg(long, default_value_t = 0)]
        core_record_bytes: usize,
        /// Take wal_group_commit, the segment size and maximum_record_bytes
        /// from this service config instead of the flags below.
        #[arg(long, conflicts_with_all = ["group_records", "group_age_ms", "segment_bytes", "no_group_commit"])]
        config: Option<PathBuf>,
        #[arg(long)]
        group_records: Option<usize>,
        #[arg(long)]
        group_age_ms: Option<u64>,
        /// Fsync every record on its own (`wal_group_commit.enabled=false`).
        #[arg(long)]
        no_group_commit: bool,
        #[arg(long, default_value_t = 67_108_864)]
        segment_bytes: u64,
        #[arg(long)]
        require_records_per_s: Option<f64>,
    },
}
fn now_ms() -> Result<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system clock before epoch")?
            .as_millis(),
    )
    .map_err(|_| "system clock overflow".into())
}
fn write_json_line(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(|e| e.to_string())?;
    out.write_all(b"\n").map_err(|e| e.to_string())
}
fn write_json(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    write_json_line(out, value)?;
    out.flush().map_err(|e| e.to_string())
}
fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        if let Some(notice) = exchange_connectors::network::halt_notice().filter(|n| *n != e) {
            eprintln!("{notice}");
        }
        if let Some(throttle) = exchange_connectors::network::throttle_stop() {
            eprintln!(
                "stopped on a venue throttle ({throttle}); exit {}: not to be restarted \
                 automatically before the venue limit has lifted",
                exchange_connectors::network::THROTTLE_STOP_EXIT
            );
        }
        std::process::exit(exchange_connectors::network::exit_code())
    }
}
fn run() -> Result<()> {
    let cli = Cli::parse();
    run_cli(cli)
}
fn run_cli(cli: Cli) -> Result<()> {
    exchange_connectors::validate_symbol(&cli.symbol)?;
    match &cli.command {
        Mode::Watchdog {
            config,
            approved_config_sha256,
            emergency_wal,
            emergency_evidence,
            maximum_source_records,
            tail_policy,
            seconds,
        } => {
            let mut config = exchange_connectors::daemon::load_approved(
                config,
                cli.maximum_bytes,
                approved_config_sha256,
            )?;
            if let Some(policy) = tail_policy {
                config.wal_tail_policy = (*policy).into();
            }
            if config.binding.venue != cli.venue
                || config.binding.environment != cli.environment
                || config.binding.contract.identity.instrument != cli.symbol
            {
                return Err("watchdog CLI/config identity mismatch".into());
            }
            // The watchdog later runs on emergency WALs elsewhere; the halt
            // file belongs to the primary state directory.
            exchange_connectors::network::arm(&exchange_connectors::daemon::state_dir(&config))?;
            let result = exchange_connectors::watchdog::run(
                config,
                emergency_wal.clone(),
                emergency_evidence.clone(),
                *maximum_source_records,
                seconds.map(Duration::from_secs),
            )?;
            write_json(&mut std::io::stdout().lock(), &result)
        }
        Mode::Status {
            socket: Some(socket),
            ..
        } => {
            let value = read_status_socket(socket, cli.maximum_bytes)?;
            if value.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
                if let Some(status) = value.get("status") {
                    write_json(&mut std::io::stdout().lock(), status)?;
                } else {
                    write_json(&mut std::io::stdout().lock(), &value)?;
                }
            } else {
                let error = value
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                let stale = value
                    .get("stale")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                return Err(format!("status not available (stale={stale}): {error}").into());
            }
            Ok(())
        }
        Mode::Monitor {
            socket,
            learner_status,
            interval_ms,
        } => {
            use std::sync::mpsc::{RecvTimeoutError, sync_channel};

            let interval = Duration::from_millis((*interval_ms).max(1));
            let (commands, input) = sync_channel(1);
            std::thread::spawn(move || {
                for line in std::io::stdin().lines() {
                    match line.as_deref().map(str::trim) {
                        Ok("r") => {
                            if commands.send(()).is_err() {
                                break;
                            }
                        }
                        Ok("q" | "") | Err(_) => break,
                        Ok(_) => {}
                    }
                }
            });
            loop {
                match read_status_socket(socket, cli.maximum_bytes) {
                    Ok(mut value) => {
                        let published = value.get_mut("status").map(serde_json::Value::take);
                        let status = published
                            .ok_or_else(|| {
                                value
                                    .get("error")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("snapshot missing")
                                    .to_owned()
                            })
                            .and_then(|published| {
                                serde_json::from_value::<mm_core::status::Status>(published)
                                    .map_err(|reason| reason.to_string())
                            });
                        match status {
                            Ok(status) => {
                                print_monitor_panel(&status);
                                if let Some(path) = &learner_status {
                                    print_learner_recovery(path);
                                }
                            }
                            Err(reason) => eprintln!("monitor: {reason}"),
                        }
                    }
                    Err(reason) => eprintln!("monitor: {reason}"),
                }
                print!(
                    "q: quit viewer · r: refresh · interval {} ms\n> ",
                    interval.as_millis()
                );
                std::io::stdout().flush().map_err(|e| e.to_string())?;
                match input.recv_timeout(interval) {
                    Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            Ok(())
        }
        Mode::ArchiveIncident {
            runlog_dir,
            incident,
        } => {
            let archived =
                exchange_connectors::runlog::incident_archive::archive(&runlog_dir, &incident)?;
            println!("{}", archived.display());
            Ok(())
        }
        Mode::Incidents { runlog_dir } => {
            use std::fs;
            let entries = fs::read_dir(&runlog_dir).map_err(|e| format!("runlog dir read: {e}"))?;
            let mut files: Vec<_> = entries
                .collect::<std::io::Result<_>>()
                .map_err(|e| format!("runlog entry read: {e}"))?;
            let mut usage = exchange_connectors::runlog::IncidentUsage::default();
            for entry in &files {
                usage
                    .add_entry(entry)
                    .map_err(|e| format!("incident usage: {e}"))?;
            }
            println!(
                "incident_snapshots={} incident_bytes={}",
                usage.snapshots, usage.bytes,
            );
            files.sort_by_key(|e| e.file_name());
            let snapshots = files.iter().rev().filter(|file| {
                let name = file.file_name();
                let name = name.to_string_lossy();
                name.starts_with("incident-")
                    && name.ends_with(".json")
                    && file.file_type().is_ok_and(|kind| kind.is_file())
            });
            for snapshot in snapshots {
                let path = snapshot.path();
                let mut after_name = snapshot.file_name();
                after_name.push(".after.ndjson");
                let after_path = runlog_dir.join(after_name);
                if after_path.is_file() {
                    println!("incident={} after={}", path.display(), after_path.display());
                } else {
                    println!("incident={} after=Unknown", path.display());
                }
            }
            for file in files
                .iter()
                .rev()
                .filter(|file| file.file_name().to_string_lossy().starts_with("runlog-"))
                .take(10)
            {
                let path = file.path();
                let content =
                    fs::read_to_string(&path).map_err(|e| format!("read {path:?}: {e}"))?;
                for line in content.lines() {
                    if let Ok(entry) = serde_json::from_str::<serde_json::Value>(line) {
                        let category = entry
                            .get("category")
                            .and_then(|v| v.as_str())
                            .unwrap_or("?");
                        let reason = entry.get("reason").and_then(|v| v.as_str()).unwrap_or("?");
                        let wal_seq = entry.get("wal_seq").and_then(|v| v.as_u64()).unwrap_or(0);
                        let detail = entry.get("detail").and_then(|v| v.as_str()).unwrap_or("");
                        println!(
                            "wal_seq={wal_seq} category={category} reason={reason} detail={detail}",
                        );
                    }
                }
            }
            Ok(())
        }
        Mode::Control { socket, input } => {
            use std::io::Read;
            let request = if let Some(input) = input {
                let mut bytes = Vec::new();
                std::fs::File::open(input)
                    .map_err(|e| e.to_string())?
                    .take(cli.maximum_bytes as u64 + 1)
                    .read_to_end(&mut bytes)
                    .map_err(|e| e.to_string())?;
                if bytes.len() > cli.maximum_bytes {
                    return Err("control input exceeds byte bound".into());
                }
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?
            } else {
                exchange_connectors::control::Request::Status
            };
            let reply = exchange_connectors::control::request(socket, &request, cli.maximum_bytes)?;
            write_json(&mut std::io::stdout().lock(), &reply)
        }
        Mode::Real {
            config,
            approved_config_sha256,
            resume,
            tail_policy,
            seconds,
        } => {
            let mut config = exchange_connectors::daemon::load_approved(
                config,
                cli.maximum_bytes,
                approved_config_sha256,
            )?;
            if let Some(policy) = tail_policy {
                config.wal_tail_policy = (*policy).into();
            }
            if config.binding.venue != cli.venue
                || config.binding.environment != cli.environment
                || config.binding.contract.identity.instrument != cli.symbol
            {
                return Err("service CLI/config identity mismatch".into());
            }
            let report = exchange_connectors::daemon::run(
                config,
                *resume,
                seconds.map(Duration::from_secs),
            )?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        Mode::LearnerEvidence {
            config,
            poll_seconds,
        } => {
            let config = exchange_connectors::daemon::load(config, cli.maximum_bytes)?;
            if cli.venue != config.binding.venue
                || cli.environment != config.binding.environment
                || cli.symbol != config.binding.contract.identity.instrument
            {
                return Err("learner deployment identity mismatch".into());
            }
            if config.model_lifecycle.is_some() {
                let config = std::sync::Arc::new(config);
                let (finished, receiver) = std::sync::mpsc::channel();
                let public_config = config.clone();
                let public_finished = finished.clone();
                let poll = Duration::from_secs(*poll_seconds);
                std::thread::Builder::new()
                    .name("public-market-learner".into())
                    .spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            exchange_connectors::model_lifecycle::public_learner::serve(
                                &public_config,
                                poll,
                            )
                        }))
                        .unwrap_or_else(|_| Err("public market learner panicked".into()));
                        let _ = public_finished.send(result);
                    })
                    .map_err(|e| e.to_string())?;
                std::thread::Builder::new()
                    .name("model-lifecycle-learner".into())
                    .spawn(move || {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            exchange_connectors::model_lifecycle::learner::serve(&config, poll)
                        }))
                        .unwrap_or_else(|_| Err("model lifecycle learner panicked".into()));
                        let _ = finished.send(result);
                    })
                    .map_err(|e| e.to_string())?;
                receiver.recv().map_err(|e| e.to_string())?
            } else if config.public_learning.is_some() {
                exchange_connectors::model_lifecycle::public_learner::serve(
                    &config,
                    Duration::from_secs(*poll_seconds),
                )
            } else {
                Err("learner requires a public learning policy".into())
            }
        }
        Mode::ModelBuild => {
            let outcome =
                exchange_connectors::model_lifecycle::run_build_job(std::io::stdin().lock())?;
            write_json(&mut std::io::stdout().lock(), &outcome)
        }
        Mode::Shadow {
            validate_only,
            config,
            resume,
            tail_policy,
            seconds,
        } => {
            let mut config = exchange_connectors::daemon::load(config, cli.maximum_bytes)?;
            if let Some(policy) = tail_policy {
                config.wal_tail_policy = (*policy).into();
            }
            if config.binding.venue != cli.venue
                || config.binding.environment != cli.environment
                || config.binding.contract.identity.instrument != cli.symbol
            {
                return Err("service CLI/config identity mismatch".into());
            }
            if *validate_only {
                config.validate()?;
                config.validate_shadow_fence()?;
                return write_json(
                    &mut std::io::stdout().lock(),
                    &serde_json::json!({
                        "validated": true,
                        "config_sha256": exchange_connectors::watchdog::configuration_hash(&config)?,
                        "instrument": config.binding.contract.identity.instrument,
                        "model_lifecycle_configured": config.model_lifecycle.is_some(),
                        "transport_enabled": false,
                        "account_observation": config.account_observation.is_some(),
                    }),
                );
            }
            let report = exchange_connectors::daemon::run_shadow(
                config,
                *resume,
                seconds.map(Duration::from_secs),
            )?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        Mode::Status {
            socket: None,
            state_dir,
            watch,
        } => loop {
            let state_dir = state_dir
                .as_ref()
                .ok_or("status requires --socket or --state-dir")?;
            let path = state_dir.join("status.json");
            let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let status: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid status.json")?;
            write_json(&mut std::io::stdout().lock(), &status)?;
            if !*watch {
                break Ok(());
            }
            std::thread::sleep(Duration::from_secs(1));
        },
        Mode::Query {
            query,
            money_decimals,
            client_id,
            start_time_ms,
            end_time_ms,
            state_dir,
        } => {
            if money_decimals.is_some() && !matches!(query, Query::LeverageBracket) {
                return Err("--money-decimals applies only to leverage-bracket".into());
            }
            exchange_connectors::network::arm(state_dir)?;
            let client = Client::new(
                cli.venue,
                cli.environment,
                Duration::from_millis(cli.timeout_ms),
                cli.maximum_bytes,
            )?;
            // Preserve the exact unsigned request identity with the response;
            // credentials and signatures must never enter this evidence.
            let (wire, private) = client.query_wire_with_time_range(
                *query,
                &cli.symbol,
                client_id.as_deref(),
                *start_time_ms,
                *end_time_ms,
            )?;
            let credentials = if private {
                Some(Credentials::from_env(cli.venue)?)
            } else {
                None
            };
            let requested_ms = now_ms()?;
            let started = Instant::now();
            let r = client.query_with_time_range(
                *query,
                &cli.symbol,
                credentials.as_ref(),
                requested_ms,
                client_id.as_deref(),
                *start_time_ms,
                *end_time_ms,
            )?;
            let received_ms = now_ms()?;
            let elapsed_ns = u64::try_from(started.elapsed().as_nanos())
                .map_err(|_| "query elapsed time overflow")?;
            let body_sha256 = exchange_connectors::hash(&r.body);
            let payload: serde_json::Value =
                serde_json::from_slice(&r.body).map_err(|_| "non-JSON REST response")?;
            let accepted = (200..300).contains(&r.status)
                && payload.get("error").is_none()
                && payload["result"] != "error"
                && !payload["code"].as_i64().is_some_and(|code| code < 0);
            let normalized = match (accepted, query, money_decimals) {
                (true, Query::Commission, _) => {
                    let (maker, taker) =
                        exchange_connectors::fees::commission_for_symbol(&cli.symbol, &r.body)?;
                    Some(serde_json::json!({"maker_fee_millibp":maker, "taker_fee_millibp":taker}))
                }
                (true, Query::LeverageBracket, Some(scale)) => {
                    let tiers = exchange_connectors::reconcile::brackets_for_symbol(
                        &cli.symbol,
                        *scale,
                        &r.body,
                    )?;
                    Some(serde_json::json!({"money_decimals":scale, "maintenance":tiers}))
                }
                _ => None,
            };
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "schema":"mm-query-evidence-v1",
                    "venue":cli.venue,"environment":cli.environment,"symbol":cli.symbol,
                    "status":r.status,"counters":r.counters,"payload":payload,
                    "accepted":accepted,"normalized":normalized,
                    "source":{
                        "method":wire.method,"path":wire.path,"parameters":wire.parameters,
                        "authenticated":private,"requested_at_ms":requested_ms,
                        "received_at_ms":received_ms,"round_trip_ns":elapsed_ns,
                        "body_sha256":body_sha256,
                        "exchange_effective_time":null,"valid_until_ms":null,
                        "completeness":"one_response_only_no_atomic_snapshot_or_history_coverage"
                    },
                    "qualification":"observation_only_no_model_or_trading_authorization"
                }),
            )?;
            if !accepted {
                return Err("REST query rejected".into());
            }
            Ok(())
        }
        Mode::ClearComplianceHalt { state_dir, sha256 } => {
            let archive = exchange_connectors::network::clear_halt(state_dir, sha256)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({"cleared":true,"archived_to":archive}),
            )
        }
        Mode::ClearRequestCooldown {
            config,
            blocked_until_ms,
            note,
        } => {
            let config = exchange_connectors::daemon::load(config, cli.maximum_bytes)?;
            if config.binding.venue != cli.venue
                || config.binding.environment != cli.environment
                || config.binding.contract.identity.instrument != cli.symbol
            {
                return Err("CLI/config identity mismatch".into());
            }
            let cleared = exchange_connectors::daemon::clear_request_cooldown(
                &config,
                *blocked_until_ms,
                note,
            )?;
            write_json(&mut std::io::stdout().lock(), &cleared)
        }
        Mode::ClearOperatorHalt {
            config,
            halt,
            confirm_halt,
            note,
        } => {
            let config = exchange_connectors::daemon::load(config, cli.maximum_bytes)?;
            if config.binding.venue != cli.venue
                || config.binding.environment != cli.environment
                || config.binding.contract.identity.instrument != cli.symbol
            {
                return Err("CLI/config identity mismatch".into());
            }
            let cleared = exchange_connectors::daemon::clear_operator_halt(
                &config,
                halt,
                confirm_halt,
                note,
            )?;
            write_json(&mut std::io::stdout().lock(), &cleared)
        }
        Mode::WalVerify { wal } => {
            let report = mm_core::engine::Engine::verify_offline(wal, cli.maximum_bytes)?;
            if report.instrument != cli.symbol {
                return Err("WAL identity mismatch".into());
            }
            write_json(&mut std::io::stdout().lock(), &report)?;
            if report.torn_tail.is_some()
                || report.checkpoints.iter().any(|(_, status)| status.is_err())
            {
                return Err("WAL tail or checkpoint integrity could not be verified".into());
            }
            Ok(())
        }
        Mode::CompactLearning { dir } => {
            let report = exchange_connectors::learning_store::compact(dir)?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        Mode::HandoffCoreAudit {
            config,
            audit_archive,
            release_local_copies,
        } => {
            use exchange_connectors::daemon;
            let config = daemon::load(config, cli.maximum_bytes)?;
            config.validate()?;
            if config.binding.venue != cli.venue
                || config.binding.environment != cli.environment
                || config.binding.contract.identity.instrument != cli.symbol
            {
                return Err(
                    "Core audit handoff scope differs from the service configuration".into(),
                );
            }
            let report = daemon::handoff_core_audit(&config, audit_archive, *release_local_copies)?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        Mode::OperatingReport {
            wal,
            audit_archive,
            opening_sequence,
            closing_sequence,
        } => {
            if cli.environment != Environment::Live {
                return Err("operating report requires a live account scope".into());
            }
            let report = exchange_connectors::action_evidence::operating::run(
                wal,
                cli.maximum_bytes,
                *opening_sequence,
                *closing_sequence,
                &cli.symbol,
                audit_archive.as_deref(),
            )?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        Mode::EvidenceReport { wal } => {
            let report = exchange_connectors::evidence_report::run(
                &exchange_connectors::evidence_report::Options {
                    wal: wal.clone(),
                    venue: cli.venue,
                    symbol: cli.symbol.clone(),
                    maximum_record_bytes: cli.maximum_bytes,
                },
            )?;
            write_json(&mut std::io::stdout().lock(), &report)?;
            for line in report.summary() {
                eprintln!("{line}");
            }
            if !report.verified() {
                return Err("evidence WAL chain verification failed".into());
            }
            Ok(())
        }
        Mode::WalBench {
            dir,
            records,
            record_bytes,
            core_records_per_record,
            core_record_bytes,
            config,
            group_records,
            group_age_ms,
            no_group_commit,
            segment_bytes,
            require_records_per_s,
        } => {
            let (group, segment_bytes, maximum_record_bytes) = if let Some(path) = config {
                let c = exchange_connectors::daemon::load(path, cli.maximum_bytes)?;
                (
                    c.wal_group_commit,
                    c.evidence_wal_segment_bytes.or(c.core_wal_segment_bytes),
                    c.maximum_record_bytes,
                )
            } else {
                let mut group = exchange_connectors::daemon::GroupCommitConfig {
                    enabled: !no_group_commit,
                    ..Default::default()
                };
                if let Some(n) = group_records {
                    group.maximum_records = *n;
                }
                if let Some(n) = group_age_ms {
                    group.maximum_age_ms = *n;
                }
                (group, Some(*segment_bytes), cli.maximum_bytes)
            };
            let mut report =
                exchange_connectors::wal_bench::run(&exchange_connectors::wal_bench::Options {
                    directory: dir.clone(),
                    records: *records,
                    record_bytes: *record_bytes,
                    core_records_per_record: *core_records_per_record,
                    core_record_bytes: *core_record_bytes,
                    group,
                    segment_bytes,
                    maximum_record_bytes,
                })?;
            if let Some(required) = require_records_per_s {
                report.required_records_per_s = Some(*required);
                report.passed = Some(report.records_per_s >= *required);
            }
            write_json(&mut std::io::stdout().lock(), &report)?;
            if report.passed == Some(false) {
                return Err(format!(
                    "wal-bench: {:.0} records/s is below the required {}",
                    report.records_per_s,
                    require_records_per_s.unwrap_or_default()
                ));
            }
            Ok(())
        }
    }
}
fn print_learner_recovery(path: &std::path::Path) {
    use std::io::Read;
    let snapshot = std::fs::File::open(path)
        .ok()
        .and_then(|file| serde_json::from_reader::<_, serde_json::Value>(file.take(4 << 20)).ok());
    let field = |key: &str| snapshot.as_ref()?.get("recovery")?.get(key);
    let loaded = field("checkpoint_loaded").and_then(|v| v.as_bool());
    println!(
        "Public learner recovery (saved snapshot): {}",
        match loaded {
            Some(true) => "checkpoint loaded",
            Some(false) => "cold start",
            None => "Unknown",
        }
    );
    if loaded == Some(true) {
        for key in [
            "wal_sequence",
            "window_records",
            "incumbent_parameters_sha256",
            "challenger_parameters_sha256",
        ] {
            let value = field(key).filter(|v| !v.is_null()).map(ToString::to_string);
            println!("  {key}: {}", value.as_deref().unwrap_or("Unknown"));
        }
    }
}

fn read_status_socket(socket: &std::path::Path, maximum_bytes: usize) -> Result<serde_json::Value> {
    use std::io::{BufRead, Read};

    let mut stream =
        UnixStream::connect(socket).map_err(|e| format!("status socket connect: {e}"))?;
    stream
        .set_write_timeout(Some(Duration::from_secs(2)))
        .map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|e| e.to_string())?;
    stream
        .write_all(b"{\"kind\":\"get_status\"}\n")
        .map_err(|e| e.to_string())?;
    let mut reply = Vec::new();
    std::io::BufReader::new(stream)
        .take((maximum_bytes as u64).saturating_add(1))
        .read_until(b'\n', &mut reply)
        .map_err(|e| e.to_string())?;
    if reply.len() > maximum_bytes {
        return Err("status response exceeds byte bound".into());
    }
    serde_json::from_slice(&reply).map_err(|e| format!("invalid status response: {e}"))
}

fn print_monitor_panel(status: &mm_core::status::Status) {
    println!("============================================================");
    println!("  SCHERIA MM  —  STATUS MONITOR  (read-only, no control)");
    println!("============================================================");
    println!(
        "  Process        : semantic={}  sequence={}  clock_ns={}",
        status.semantic.label(),
        status.sequence,
        status.clock_ns
    );
    println!(
        "  Model          : version={:?}  calibration={:?}",
        status.model_version, status.calibration_version
    );
    println!("  Model fault    : {:?}", status.model_fault);
    println!("  Model unavailable: {:?}", status.model_unavailable);
    println!(
        "  Market         : book_valid={}  public_age_ns={}  health_remaining_ns={:?}",
        status.book_valid, status.public_age_ns, status.health_remaining_ns
    );
    println!(
        "  Position       : {}  cash={}  marked_wealth={:?}",
        status.position, status.equivalent_cash, status.marked_wealth
    );
    println!(
        "  Orders         : active={}  pending={}  unknown={}",
        status.active_orders, status.pending_commands, status.unknown_commands
    );
    println!(
        "  Readiness      : observation={:?}  belief={:?}  value={:?}",
        status
            .last_action_readiness
            .as_ref()
            .map(|r| r.observation.ready()),
        status
            .last_action_readiness
            .as_ref()
            .map(|r| r.belief.ready()),
        status
            .last_action_readiness
            .as_ref()
            .map(|r| r.value.ready())
    );
    println!("  Disposition    : {:?}", status.readiness_disposition);
    println!(
        "  Authorized     : {:?}",
        status
            .last_action_readiness
            .as_ref()
            .map(|r| r.authorized.ready())
    );
    println!("  Deadman armed  : {}", status.deadman_armed);
    println!("  Halt reasons   : {:?}", status.halt_reasons);
    println!("  Recovery issues: {:?}", status.recovery_issues);
    println!("  Resource risks : {:?}", status.risk_resources);
    println!(
        "  Snapshot       : snapshot_ns={}  stale_ms={:?}",
        status.snapshot_ns, status.stale_ms
    );
    println!("------------------------------------------------------------");
}
