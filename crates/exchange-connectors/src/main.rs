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
    time::{Duration, Instant},
};
#[derive(Parser)]
#[command(about = "Binance USD-M service and operator commands")]
struct Cli {
    #[arg(long, value_enum)]
    venue: Venue,
    #[arg(long, value_enum)]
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
    /// Independently fence and recover a failed owner into an emergency Core WAL.
    Watchdog {
        #[arg(long)]
        config: PathBuf,
        /// SHA-256 passed by the verified launch authorization; checked before parsing.
        #[arg(long)]
        approved_config_sha256: String,
        #[arg(long)]
        emergency_wal: PathBuf,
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
        /// Refresh until the viewer exits.
        #[arg(long)]
        watch: bool,
        /// The same instance's public-learner.json, for saved recovery evidence.
        #[arg(long, requires_all = ["socket", "watch"])]
        learner_status: Option<PathBuf>,
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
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
    /// The WebSocket API's own request limits (`rateLimits` of one unsigned
    /// `session.status` on the command endpoint), for the configuration
    /// generator. Sends no key material.
    WsLimits {
        /// Directory checked for, and receiving, compliance_halt.json.
        #[arg(long, default_value = ".")]
        state_dir: std::path::PathBuf,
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
    /// Release a reviewed halt offline under its specific clearance conditions.
    ClearHalt {
        #[command(subcommand)]
        command: HaltRelease,
    },
    /// Check retained WAL frame hashes and stored checkpoint anchors.
    WalVerify {
        #[arg(long)]
        wal: PathBuf,
    },
    /// The open exposure at the head of a WAL (strict tail): position,
    /// live orders and commands without a final result. The handback takes
    /// a watchdog ledger only once it holds none, so no inventory or order
    /// is left unprotected while the Trader starts.
    WalExposure {
        #[arg(long)]
        wal: PathBuf,
    },
    /// Reconcile the closed operating period recorded in a Core checkpoint.
    OperatingReport {
        /// Optional account statement, conversion intervals and capacity evidence.
        #[arg(long)]
        volume_evidence: Option<PathBuf>,
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        checkpoint: PathBuf,
    },
    /// The persistent-format versions this binary reads and writes (Core
    /// state/WAL, control snapshot, model, online statistics), offline: the
    /// deployment entry compares them with an instance's to tell a
    /// compatible update from a migration to a new WAL.
    Versions,
    /// Validate a complete execution config offline without requesting credentials.
    ValidateExecution {
        #[arg(long)]
        config: PathBuf,
    },
}

#[derive(Subcommand)]
enum HaltRelease {
    /// Archive a reviewed compliance_halt.json so the next start is allowed.
    /// Offline; the SHA-256 must match the file being released.
    Compliance {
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
    RequestCooldown {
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
    Operator {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        halt: String,
        #[arg(long)]
        confirm_halt: String,
        #[arg(long)]
        note: String,
    },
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
impl Cli {
    fn check_identity(&self, config: &exchange_connectors::daemon::ConfigFile) -> Result<()> {
        if config.binding.venue != self.venue || config.binding.environment != self.environment
            || config.binding.contract.identity.instrument != self.symbol
        {
            return Err("CLI/config identity mismatch".into());
        }
        Ok(())
    }

    fn load_config(&self, path: &std::path::Path) -> Result<exchange_connectors::daemon::ConfigFile> {
        let config = exchange_connectors::daemon::load(path, self.maximum_bytes)?;
        self.check_identity(&config)?;
        Ok(config)
    }

    fn approved(
        &self, path: &std::path::Path, digest: &str, tail: Option<TailPolicy>, role: &str,
    ) -> Result<exchange_connectors::daemon::ConfigFile> {
        let mut config = exchange_connectors::daemon::load_approved(path, self.maximum_bytes, digest)?;
        self.check_identity(&config).map_err(|reason| format!("{role} {reason}"))?;
        if let Some(policy) = tail {
            config.wal_tail_policy = policy.into();
        }
        Ok(config)
    }
}

fn run_cli(cli: Cli) -> Result<()> {
    exchange_connectors::validate_symbol(&cli.symbol)?;
    match &cli.command {
        Mode::Watchdog {
            config,
            approved_config_sha256,
            emergency_wal,
            maximum_source_records,
            tail_policy,
            seconds,
        } => {
            let config = cli.approved(config, approved_config_sha256, *tail_policy, "watchdog")?;
            // The watchdog later runs on emergency WALs elsewhere; the halt
            // file belongs to the primary state directory.
            exchange_connectors::network::arm(&exchange_connectors::daemon::state_dir(&config))?;
            let result = exchange_connectors::watchdog::run(
                config,
                emergency_wal.clone(),
                *maximum_source_records,
                seconds.map(Duration::from_secs),
            )?;
            write_json(&mut std::io::stdout().lock(), &result)
        }
        Mode::Status {
            socket: Some(socket),
            watch: false,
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
        Mode::Status {
            socket: Some(socket),
            watch: true,
            learner_status,
            interval_ms,
            ..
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
                            Err(reason) => eprintln!("status: {reason}"),
                        }
                    }
                    Err(reason) => eprintln!("status: {reason}"),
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
            let config = cli.approved(config, approved_config_sha256, *tail_policy, "service")?;
            let report = exchange_connectors::daemon::run(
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
            interval_ms,
            ..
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
            std::thread::sleep(Duration::from_millis((*interval_ms).max(1)));
        },
        Mode::WsLimits { state_dir } => {
            use exchange_connectors::binance_request_load as load;
            exchange_connectors::network::arm(state_dir)?;
            let requested_ms = exchange_connectors::rest::system_wall_ms()?;
            let answer = exchange_connectors::command_link::read_ws_rate_limits(
                Duration::from_millis(cli.timeout_ms), cli.maximum_bytes,
            )?;
            let windows = load::parse_ws_rate_limits(&answer["rateLimits"])?;
            let limits: std::collections::BTreeMap<_, _> = windows.iter()
                .filter(|(key, _)| key.starts_with(load::WS_WEIGHT_PREFIX))
                .map(|(key, (limit, _))| (key.clone(), limit.clone())).collect();
            if limits.is_empty() {
                return Err("WebSocket API answer has no REQUEST_WEIGHT window".into());
            }
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "schema": "mm-ws-limits-v1",
                    "venue": cli.venue, "environment": cli.environment,
                    "status": answer["status"], "rate_limits": answer["rateLimits"],
                    "counters": load::ws_counters(&windows),
                    "command_costs": load::initial_costs(&limits),
                    "limits": limits,
                    "weight_spent": {"handshake": load::WS_HANDSHAKE.ip_weight,
                                     "session.status": load::WS_SESSION_STATUS.ip_weight},
                    "requested_at_ms": requested_ms, "received_at_ms": exchange_connectors::rest::system_wall_ms()?,
                }),
            )
        }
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
            let prepared = Client::prepare_query(
                *query, &cli.symbol, client_id.as_deref(), *start_time_ms, *end_time_ms,
            )?;
            let private = prepared.authenticated();
            let credentials = private.then(Credentials::from_env).transpose()?;
            let requested_ms = exchange_connectors::rest::system_wall_ms()?;
            let started = Instant::now();
            let (wire, r) = client.query(prepared, credentials.as_ref(), requested_ms)?;
            let received_ms = exchange_connectors::rest::system_wall_ms()?;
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
                (true, Query::Instruments, _) => {
                    use exchange_connectors::binance_request_load as load;
                    let spec = exchange_connectors::protocol::metadata::compile(&payload, &cli.symbol, 1)?;
                    if spec.status != "TRADING" {
                        return Err("instrument is not trading".into());
                    }
                    let mut limits = load::parse_limits(&payload)?;
                    // USD-M connection attempts per IP and inbound messages per socket.
                    // Sharing one message window across links covers each individual socket.
                    use mm_core::request_budget::Limit;
                    limits.insert("ws-connect-local".into(), Limit { window_ms: 300_000, capacity: 300 });
                    limits.insert("ws-message-local".into(), Limit { window_ms: 1_000, capacity: 10 });
                    Some(serde_json::json!({
                        "rules": spec.rules, "market_rules": spec.market_rules,
                        "settlement_currency": spec.margin_asset, "price_band": spec.percent_price,
                        "liquidation_fee_18": spec.liquidation_fee_18,
                        "limits": limits, "command_costs": load::initial_costs(&limits),
                        "maximum_ban_ms": mm_core::request_budget::DOCUMENTED_MAXIMUM_BAN_MS,
                    }))
                }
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
        Mode::ClearHalt {
            command: HaltRelease::Compliance { state_dir, sha256 },
        } => {
            let archive = exchange_connectors::network::clear_halt(state_dir, sha256)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({"cleared":true,"archived_to":archive}),
            )
        }
        Mode::ClearHalt {
            command: HaltRelease::RequestCooldown { config, blocked_until_ms, note },
        } => {
            let config = cli.load_config(config)?;
            let cleared = exchange_connectors::daemon::clear_request_cooldown(
                &config,
                *blocked_until_ms,
                note,
            )?;
            write_json(&mut std::io::stdout().lock(), &cleared)
        }
        Mode::ClearHalt {
            command: HaltRelease::Operator { config, halt, confirm_halt, note },
        } => {
            let config = cli.load_config(config)?;
            let cleared = exchange_connectors::daemon::clear_operator_halt(
                &config,
                halt,
                confirm_halt,
                note,
            )?;
            write_json(&mut std::io::stdout().lock(), &cleared)
        }
        Mode::Versions => {
            write_json(&mut std::io::stdout().lock(), &serde_json::json!({
                "state": mm_core::engine::STATE_VERSION,
                "snapshot": mm_core::control::snapshot::SNAPSHOT_SCHEMA_VERSION,
                "model": mm_core::control::model::MODEL_SCHEMA_VERSION,
                "online_stats": mm_core::joint::online::ONLINE_STATS_VERSION,
                "learning_checkpoint": exchange_connectors::model_lifecycle::LEARNING_CHECKPOINT,
            }))?;
            Ok(())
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
        Mode::WalExposure { wal } => {
            let state = mm_core::engine::Engine::inspect_state(
                wal, cli.maximum_bytes, mm_core::journal::TailPolicy::Strict,
            )?;
            if state.config.contract.identity.instrument != cli.symbol {
                return Err("WAL identity mismatch".into());
            }
            write_json(&mut std::io::stdout().lock(), &serde_json::json!({
                "position": state.ledger.position,
                "position_confirmed": state.position_confirmed,
                "live_orders": state.active_orders().len(),
                "pending_commands": state.pending_commands().count(),
            }))
        }
        Mode::OperatingReport { config, checkpoint, volume_evidence } => {
            let config = cli.load_config(config)?;
            let evidence = volume_evidence.as_ref().map(|path| -> Result<Vec<u8>> {
                use std::io::Read;
                let mut bytes = Vec::new();
                std::fs::File::open(path).map_err(|e| e.to_string())?
                    .take((cli.maximum_bytes as u64).saturating_add(1))
                    .read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                if bytes.len() > cli.maximum_bytes { return Err("volume evidence exceeds input limit".into()); }
                Ok(bytes)
            }).transpose()?;
            let report = exchange_connectors::operating_report::run(
                checkpoint, &config.binding, evidence.as_deref(),
            )?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        Mode::ValidateExecution { config } => {
            let config = cli.load_config(config)?;
            config.validate_execution_start()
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
        "  Model          : sha256={:?}  epoch={}",
        status.model_sha256, status.model_epoch
    );
    println!(
        "  Control        : sha256={:?}  valid_until_ns={:?}",
        status.control_sha256, status.control_valid_until_ns
    );
    println!("  Market         : degraded={:?}  trades={:?}", status.market_degraded, status.market_trades);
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
    if let Some(decision) = &status.last_decision {
        println!(
            "  Decision       : seq={}  choice={}  chosen={:?}  candidates={}  current={}",
            decision.sequence, decision.choice, decision.chosen, decision.candidates, decision.current
        );
    } else {
        println!("  Decision       : none");
    }
    println!("  Deadman armed  : {}", status.deadman_armed);
    println!("  Halt reasons   : {:?}", status.halt_reasons);
    println!("  Recovery issues: {:?}", status.recovery_issues);
    println!(
        "  Snapshot       : snapshot_ns={}  stale_ms={:?}",
        status.snapshot_ns, status.stale_ms
    );
    println!("------------------------------------------------------------");
}
