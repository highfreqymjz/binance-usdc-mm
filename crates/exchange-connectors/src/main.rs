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
    LearnerEvidence { #[arg(long)] config: PathBuf, #[arg(long, default_value_t = 30)] poll_seconds: u64 },
    /// Offline compile and pack a fixed model release; never authenticates or sends.
    #[cfg(feature = "offline-tools")]
    BuildRelease {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Produce a structurally validated model for hard no-send Shadow only.
        #[arg(long)]
        diagnostic_only: bool,
    },
    /// Verify a fixed release without running the service: hashes, schema,
    /// support, provenance of every error term, and (unless
    /// `--structural-only`) a full rebuild from the release's own program
    /// and error inputs that must give the same artifact hash, and a
    /// recomputation of its calibration from `--dataset` and `--plan` that
    /// must give the same component qualifications, fitted program and
    /// data identity.
    #[cfg(feature = "offline-tools")]
    VerifyRelease {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        structural_only: bool,
        /// Verify a no-send diagnostic artifact without claiming Real admission.
        #[arg(long)]
        diagnostic_only: bool,
        /// The exported dataset the release was calibrated on.
        #[arg(long, required_unless_present = "structural_only")]
        dataset: Option<PathBuf>,
        /// The calibration plan it was calibrated with.
        #[arg(long, required_unless_present = "structural_only")]
        plan: Option<PathBuf>,
        /// Write the compiled support, generator fields and observation channels as JSONL.
        #[arg(long)]
        joint_support_report: Option<PathBuf>,
        #[arg(long)]
        action_evidence: Option<PathBuf>,
    },
    /// Offline: fit declared release parameters from a compatible exported
    /// dataset (`release_calibration::Plan` + `export-training` Dataset).
    /// Writes a `ReleaseBuild` (`--output`) and a fit report (`--report`);
    /// never authenticates or sends.
    #[cfg(feature = "offline-tools")]
    CalibrateRelease {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        dataset: PathBuf,
        /// Causal Core-WAL own-order dataset from `export-action-evidence`.
        /// Without it no risk action can receive real-execution qualification.
        #[arg(long)]
        action_evidence: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        report: PathBuf,
    },
    /// Offline: the export spec and the generated calibration plan of a
    /// release (`release_builder`) from the service config (its contract
    /// from the venue's rules) and an evaluation mandate. Prints the size
    /// of the value domain.
    #[cfg(feature = "offline-tools")]
    ReleasePlan {
        #[arg(long)]
        service: PathBuf,
        #[arg(long)]
        mandate: PathBuf,
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        plan: PathBuf,
        /// Measured one-way execution latency of the deployment (s): the
        /// Hawkes decay identifiability bound of the generated fit.
        #[arg(long)]
        execution_latency_seconds: f64,
        /// Real Core WAL: the joint seed and seed catalog are derived from
        /// its final recorded state instead of being supplied by hand.
        #[arg(long)]
        core_wal: Option<PathBuf>,
    },
    /// Forecast an actual order action at a verified, read-only Core WAL prefix.
    #[cfg(feature = "offline-tools")]
    ForecastOrderAction {
        #[arg(long)]
        core_wal: PathBuf,
        #[arg(long)]
        sequence: u64,
        #[arg(long)]
        chain_hash: String,
        /// Omit to compare every released single Post, Cancel and Reduce against Keep.
        #[arg(long)]
        action: Vec<String>,
        /// Frozen action evidence through an earlier or equal authenticated WAL cut.
        #[arg(long)]
        action_evidence: Option<PathBuf>,
        /// Original raw service WAL used to recover venue execution and event times.
        #[arg(long, requires = "action_evidence")]
        raw_evidence_wal: Option<PathBuf>,
        #[arg(long)]
        horizon_ns: u64,
    },
    /// Fit and score public aggTrade side arrivals with production Hawkes memory.
    #[cfg(feature = "offline-tools")]
    ScorePublicTrades {
        #[arg(long)]
        csv: PathBuf,
        #[arg(long)]
        csv_sha256: String,
        #[arg(long)]
        split_ms: u64,
    },
    /// Score frozen public Mid-direction forecasts on one USD-M bookTicker CSV day.
    #[cfg(feature = "offline-tools")]
    ScorePublicBook {
        #[arg(long)]
        csv: PathBuf,
        /// SHA-256 of the CSV extracted from the checksum-verified official ZIP.
        #[arg(long)]
        csv_sha256: String,
        /// First holdout second (UTC Unix milliseconds, on a whole second).
        #[arg(long)]
        split_ms: u64,
        /// Emit one JSON line per observed holdout origin (including immature labels).
        #[arg(long)]
        rows: bool,
    },
    /// Offline: diagnostic prequential comparison of two model lineages
    /// (learning logs with `prediction_scored` records) on the same real
    /// observations, held out from --split-ns (nominal threshold at --alpha).
    #[cfg(feature = "offline-tools")]
    ComparePrequential {
        #[arg(long)]
        model: PathBuf,
        #[arg(long)]
        baseline: PathBuf,
        #[arg(long)]
        split_ns: u64,
        #[arg(long, default_value_t = 0.01)]
        alpha: f64,
    },
    /// Offline and read-only: derive real own-order lifecycle evidence from
    /// the causal Core WAL. Never repairs the WAL, authenticates or sends.
    #[cfg(feature = "offline-tools")]
    ExportActionEvidence {
        #[arg(long)]
        wal: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Horizon after each decision at which the official mark values the
        /// realized account path.
        #[arg(long)]
        maturity_ns: u64,
        #[arg(long, value_enum, default_value = "strict")]
        tail_policy: TailPolicy,
    },
    /// Offline: run a real evidence WAL through the
    /// production Session and export observed feature sequences.
    #[cfg(feature = "offline-tools")]
    ExportTraining {
        #[arg(long)]
        service: PathBuf,
        #[arg(long)]
        spec: PathBuf,
        #[arg(long)]
        evidence_wal: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        maximum_records: Option<u64>,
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
        #[arg(long, default_value_t = 1000)]
        interval_ms: u64,
    },
    /// Read-only incident query: list Incident Ring records from the runlog
    /// directory and their evidence references.
    Incidents {
        #[arg(long)]
        runlog_dir: PathBuf,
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
        #[arg(long)]
        client_id: Option<String>,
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
    /// Offline and read-only: replay one recorded Shadow decision at its
    /// input cut of a real Core WAL and print where its wall time went, by
    /// stage (`qvi::profile::Stage`). `--config` is the instance's own
    /// config (its lifecycle mandate's support and market age), `--now-ns`
    /// the decision record's `evaluated_ns`. No deadline is applied, so the
    /// whole cost of every stage is measured.
    #[cfg(feature = "offline-tools")]
    ReplayDecision {
        #[arg(long)]
        core_wal: PathBuf,
        #[arg(long)]
        sequence: u64,
        #[arg(long)]
        chain_hash: String,
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        now_ns: u64,
        /// Stop the decision at this wall-clock deadline (the stage
        /// proportions stay measurable); omitted, no deadline.
        #[arg(long)]
        deadline_seconds: Option<f64>,
    },
    /// Offline and read-only: replay a core WAL from its start (every
    /// segment in place) and print the first record after which the Core
    /// carries a model fault, with the fault and the event kind; the
    /// replay re-runs the filter, so the fault is reproduced, not read.
    #[cfg(feature = "offline-tools")]
    WalFirstFault {
        #[arg(long)]
        wal: PathBuf,
    },
    /// Offline and read-only: verify a core WAL's hash chain and every
    /// checkpoint beside it, and print a JSON report. Exits non-zero when the
    /// state cannot be rebuilt or two rebuilds disagree.
    #[cfg(feature = "offline-tools")]
    WalVerify {
        #[arg(long)]
        wal: PathBuf,
        /// Also replay from record 1 and compare with every checkpoint
        /// (needs every segment in place; slow on long WALs).
        #[arg(long)]
        full_replay: bool,
    },
    /// Offline: write a checkpoint of a core WAL after record --through
    /// (default: its last record), replaying from the newest usable
    /// checkpoint or from record 1. The WAL itself is not modified.
    #[cfg(feature = "offline-tools")]
    WalCheckpoint {
        #[arg(long)]
        wal: PathBuf,
        #[arg(long)]
        through: Option<u64>,
    },
    /// Offline and read-only: data-quality report of an evidence WAL (in
    /// place, sealed segments and archive/): hash chain, counts, connections
    /// and disconnect reasons, book sequence continuity, snapshots, receive
    /// clock, exchange-minus-receive time, silences and rates per data
    /// category, faults. JSON on stdout, a summary on stderr; exits non-zero
    /// when the chain is damaged.
    #[cfg(feature = "offline-tools")]
    EvidenceReport {
        #[arg(long)]
        wal: PathBuf,
    },
    /// Offline forward scoring and real-account KPIs (V_all, maker share,
    /// fees, net trading wealth, e_all, markouts) from the own-order
    /// learning evidence in --dir, recomputed against the complete retained
    /// Core WAL and account contract from --config.
    #[cfg(feature = "offline-tools")]
    LearningReport {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        dir: PathBuf,
    },
    /// Compress sealed learning segments while preserving every canonical batch.
    #[cfg(feature = "offline-tools")]
    CompactLearning {
        #[arg(long)]
        dir: PathBuf,
    },
    /// Offline WAL write benchmark of the disk under --dir: the service's
    /// journal path (evidence plus core WAL, evidence fsync barrier, group
    /// commit, segment rotation) for --records records, then its files are
    /// removed. Prints a JSON report; exits non-zero below
    /// --require-records-per-s.
    #[cfg(feature = "offline-tools")]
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
#[cfg(feature = "offline-tools")]
fn create(path: &PathBuf) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())
}
#[cfg(feature = "offline-tools")]
fn read_bounded(path: &PathBuf, maximum: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| e.to_string())?
        .take(maximum as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() > maximum {
        return Err("release input exceeds byte bound".into());
    }
    Ok(bytes)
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
    #[cfg(feature = "offline-tools")]
    if offline_command(&cli.command) {
        return Err("offline commands are available only through exchange-offline".into());
    }
    run_cli(cli)
}
#[cfg(feature = "offline-tools")]
fn offline_command(command: &Mode) -> bool {
    matches!(
        command,
        Mode::BuildRelease { .. }
            | Mode::VerifyRelease { .. }
            | Mode::CalibrateRelease { .. }
            | Mode::ReleasePlan { .. }
            | Mode::ExportActionEvidence { .. }
            | Mode::ComparePrequential { .. }
            | Mode::ScorePublicBook { .. }
            | Mode::ScorePublicTrades { .. }
            | Mode::ForecastOrderAction { .. }
            | Mode::ExportTraining { .. }
            | Mode::WalVerify { .. }
            | Mode::WalFirstFault { .. }
            | Mode::ReplayDecision { .. }
            | Mode::WalCheckpoint { .. }
            | Mode::EvidenceReport { .. }
            | Mode::LearningReport { .. }
            | Mode::CompactLearning { .. }
            | Mode::WalBench { .. }
    )
}
#[cfg(feature = "offline-tools")]
pub fn run_offline() -> Result<()> {
    let cli = Cli::parse();
    if !offline_command(&cli.command) {
        return Err("exchange-offline accepts only offline commands".into());
    }
    run_cli(cli)
}
fn run_cli(cli: Cli) -> Result<()> {
    exchange_connectors::validate_symbol(&cli.symbol)?;
    match &cli.command {
        #[cfg(feature = "offline-tools")]
        Mode::ForecastOrderAction { core_wal, sequence, chain_hash, action, horizon_ns, action_evidence, raw_evidence_wal } => {
            use exchange_connectors::{action_evidence::{Dataset, coverage}, learning_store::CoreWatermark};
            let hash = mm_core::journal::parse_hex(chain_hash).ok_or("invalid Core chain hash")?;
            let cut = CoreWatermark { sequence: *sequence, chain_hash: mm_core::journal::hex(&hash) };
            let core = mm_core::engine::Engine::inspect_history_through(
                core_wal, cli.maximum_bytes, *sequence, hash, |_, _, _, _| Ok(()),
            )?;
            if core.config.contract.identity.instrument != cli.symbol {
                return Err("order forecast symbol differs from the recorded contract".into());
            }
            let dataset: Option<Dataset> = action_evidence.as_ref().map(|path| {
                serde_json::from_slice(&read_bounded(path, cli.maximum_bytes)?).map_err(|e| e.to_string())
            }).transpose()?;
            let artifact = core.continuous.as_ref().ok_or("active release absent")?;
            let history = dataset.as_ref().map(|dataset| {
                coverage::ForecastHistory::open(dataset, &core, core_wal, cli.maximum_bytes, &cut)
            }).transpose()?;
            let menu = mm_core::joint::qvi_runtime::action_outcome::economic_action_menu(&core)?;
            let groups: std::collections::BTreeMap<_, _> = menu.iter().flat_map(|(group, ids)| {
                ids.iter().map(move |id| (*id, *group))
            }).collect();
            let mut actions = vec![artifact.baseline_action.as_str()];
            if action.is_empty() {
                actions.extend(groups.keys().copied().filter(|id| *id != artifact.baseline_action.as_str()));
            } else {
                for id in action {
                    if !actions.contains(&id.as_str()) { actions.push(id.as_str()); }
                }
            }
            let mut best = std::collections::BTreeMap::new();
            let mut evaluated = std::collections::BTreeMap::new();
            let mut valued = std::collections::BTreeMap::new();
            let mut baseline_value = None;
            // Joint path cells can be large. Retain just the baseline value and group
            // summaries after writing each row, regardless of the released lot domain.
            use std::io::Write as _;
            let mut output = std::io::BufWriter::new(std::io::stdout().lock());
            output.write_all(b"{\"actions\":[").map_err(|e| e.to_string())?;
            for (index, id) in actions.into_iter().enumerate() {
                let base_id = id.split_once("@review:").map_or(id, |(base, _)| base);
                let group = groups.get(base_id).copied();
                if let Some(group) = group { *evaluated.entry(group).or_insert(0usize) += 1; }
                let mut row = serde_json::json!({"action": id, "economic_action": group});
                match mm_core::joint::qvi_runtime::action_outcome::forecast_order_action(&core, id, *horizon_ns) {
                    Ok(evaluation) => {
                        row["plan"] = serde_json::json!(evaluation.plan);
                        row["review_seconds"] = serde_json::json!(evaluation.review_seconds);
                        row["withdrawn_commands"] = serde_json::json!(evaluation.withdrawn_commands);
                        row["held_commands"] = serde_json::json!(evaluation.held_commands);
                        match evaluation.continuation {
                            Ok(value) => {
                                if let Some(group) = group {
                                    *valued.entry(group).or_insert(0usize) += 1;
                                    let slot = best.entry(group).or_insert((id, value.modeled_final_estimate));
                                    if value.modeled_final_estimate > slot.1 { *slot = (id, value.modeled_final_estimate); }
                                }
                                if id == artifact.baseline_action {
                                    baseline_value = Some(value.clone());
                                }
                                if let Some(base) = &baseline_value {
                                    row["modeled_value_minus_baseline"] = serde_json::json!(value.modeled_final_estimate - base.modeled_final_estimate);
                                    if let Some((candidate, reference)) = value.incremental_bound.zip(base.incremental_bound) {
                                        let difference = value.stage.accrued_wealth.add(candidate)?
                                            .sub(base.stage.accrued_wealth.add(reference)?)?;
                                        row["value_difference_bound"] = serde_json::json!(difference);
                                    }
                                }
                                row["continuation"] = serde_json::json!(value);
                            }
                            Err(reason) => row["continuation_unavailable"] = reason.into(),
                        }
                        match evaluation.forecast {
                            Ok(forecast) => {
                                let mut coverage = history.as_ref().map(|history| history.for_action(&forecast)).transpose()?;
                                if let (Some(path), Some(report)) = (raw_evidence_wal, coverage.as_mut()) {
                                    report.attach_execution_clocks(path, cli.maximum_bytes, &cli.symbol, &core.config.contract.identity.account)?;
                                }
                                let support = coverage.as_ref().map_or(coverage::FillSupport::Unidentified, |s|s.mature_fill_support);
                                match artifact.forecast_bundle_stage(&forecast) {
                                    Ok(stage) => row["stage"] = serde_json::json!(stage),
                                    Err(reason) => row["stage_unavailable"] = reason.into(),
                                }
                                row["own_fill_support"] = serde_json::json!(support);
                                row["evidence"] = serde_json::json!(coverage);
                                row["forecast"] = serde_json::json!(forecast);
                            }
                            Err(reason) => row["forecast_unavailable"] = reason.into(),
                        }
                    }
                    Err(reason) => row["unavailable"] = reason.into(),
                }
                if index != 0 { output.write_all(b",").map_err(|e| e.to_string())?; }
                serde_json::to_writer(&mut output, &row).map_err(|e| e.to_string())?;
            }
            let comparison: std::collections::BTreeMap<_, _> = menu.iter().map(|(&group, ids)| {
                let estimate = best.get(group);
                (group, serde_json::json!({
                    "released_base_actions": ids.len(),
                    "evaluated_rows": evaluated.get(group).copied().unwrap_or(0),
                    "valued_rows": valued.get(group).copied().unwrap_or(0),
                    "best_valued_action": estimate.map(|&(id, _)| id),
                    "best_modeled_final_wealth": estimate.map(|&(_, value)| value),
                }))
            }).collect();
            let header = serde_json::json!({
                "cut": cut, "baseline": artifact.baseline_action, "comparison": comparison,
                "selection": if action.is_empty() { "released_single_commands" } else { "requested_actions" },
                "terminal_time_ns": artifact.model_deadline_ns(artifact.value_terminal_time()?)?,
                "exit_policy_identity": artifact.approved_exit_policy_identity()?,
                "paired_policy_identity": artifact.paired_policy_identity()?,
                "value_hash": artifact.value_hash()?, "horizon_ns": horizon_ns,
            });
            output.write_all(b"]").map_err(|e| e.to_string())?;
            for (key, value) in header.as_object().unwrap() {
                output.write_all(b",").map_err(|e| e.to_string())?;
                serde_json::to_writer(&mut output, key).map_err(|e| e.to_string())?;
                output.write_all(b":").map_err(|e| e.to_string())?;
                serde_json::to_writer(&mut output, value).map_err(|e| e.to_string())?;
            }
            output.write_all(b"}\n").and_then(|_| output.flush()).map_err(|e| e.to_string())?;
            Ok(())
        }
        #[cfg(feature = "offline-tools")]
        Mode::BuildRelease {
            input,
            output,
            diagnostic_only,
        } => {
            let bytes = read_bounded(input, cli.maximum_bytes)?;
            let request: mm_core::contracts::ReleaseBuild =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let release = if *diagnostic_only {
                request.build_diagnostic()?
            } else {
                request.build()?
            };
            write_json(&mut create(output)?, &release)
        }
        #[cfg(feature = "offline-tools")]
        Mode::VerifyRelease {
            input,
            structural_only,
            diagnostic_only,
            dataset,
            plan,
            action_evidence,
            joint_support_report,
        } => {
            let bytes = read_bounded(input, cli.maximum_bytes)?;
            let release: mm_core::contracts::ModelRelease =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let started = std::time::Instant::now();
            if *diagnostic_only {
                release.validate()?;
            } else {
                release.admit()?;
            }
            if !*structural_only {
                let (Some(dataset), Some(plan)) = (dataset, plan) else {
                    return Err("verify-release needs --dataset and --plan".into());
                };
                let plan: exchange_connectors::release_calibration::Plan =
                    serde_json::from_slice(&read_bounded(plan, cli.maximum_bytes)?)
                        .map_err(|e| format!("{}: {e}", plan.display()))?;
                exchange_connectors::release_calibration::verify_calibration(
                    &release,
                    &plan,
                    &read_bounded(dataset, cli.maximum_bytes)?,
                    action_evidence
                        .as_ref()
                        .map(|p| read_bounded(p, cli.maximum_bytes))
                        .transpose()?
                        .as_deref(),
                )?;
                if *diagnostic_only {
                    release.verify_rebuild_diagnostic()?;
                } else {
                    release.verify_rebuild()?;
                }
            }
            if let Some(path) = joint_support_report {
                let support = release.joint_support()?;
                let mut out = std::io::BufWriter::new(create(path)?);
                write_json_line(&mut out, &("support", &support))?;
                for (mode, flows) in support.flows_by_mode.iter().enumerate() {
                    for &flow in flows {
                        support.visit_flow_fields(mode, flow, |key, field, range| {
                            write_json_line(&mut out, &("field", mode, flow, key, field, range))
                        })?;
                        support.visit_receipt_channels(mode, flow, |signature, label, channel| {
                            write_json_line(&mut out, &("channel", mode, flow, signature, label, channel))
                        })?;
                    }
                }
                write_json_line(&mut out, &("complete", &support.release_fingerprint))?;
                out.flush().map_err(|e| e.to_string())?;
            }
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({"validated": true, "rebuilt": !structural_only,
                    "diagnostic_only": *diagnostic_only,
                    "production_admitted": !*diagnostic_only,
                    "calibration_recomputed": !structural_only,
                    "seconds": started.elapsed().as_secs_f64(),
                    "artifact_hash": release.artifact_hash,
                    "paired_policy_identity": release.artifact.paired_policy_identity()?,
                    "unknown_error_terms": release.artifact.unknown_value_errors()}),
            )
        }
        #[cfg(feature = "offline-tools")]
        Mode::CalibrateRelease {
            plan,
            dataset,
            action_evidence,
            output,
            report,
        } => {
            use exchange_connectors::release_calibration;
            let plan: release_calibration::Plan =
                serde_json::from_slice(&read_bounded(plan, cli.maximum_bytes)?)
                    .map_err(|e| format!("{}: {e}", plan.display()))?;
            let dataset = read_bounded(dataset, cli.maximum_bytes)?;
            let action_evidence = action_evidence
                .as_ref()
                .map(|path| read_bounded(path, cli.maximum_bytes))
                .transpose()?;
            let (build, fitted) =
                release_calibration::calibrate(&plan, &dataset, action_evidence.as_deref())?;
            write_new_json(output, &build)?;
            write_new_json(report, &fitted)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "calibration_version": fitted.calibration_version,
                    "dataset_sha256": fitted.dataset_sha256,
                    "no_data": fitted.no_data,
                }),
            )
        }
        #[cfg(feature = "offline-tools")]
        Mode::ReleasePlan {
            service,
            mandate,
            spec,
            plan,
            execution_latency_seconds,
            core_wal,
        } => {
            use exchange_connectors::{release_builder::Generator, release_calibration::Plan};
            let config = exchange_connectors::daemon::load(service, cli.maximum_bytes)?;
            let mut value: serde_json::Value =
                serde_json::from_slice(&read_bounded(mandate, cli.maximum_bytes)?)
                    .map_err(|e| format!("{}: {e}", mandate.display()))?;
            let mut recorded_mark: Option<i64> = None;
            let mut recorded_account = None;
            if let Some(wal) = core_wal {
                let request: exchange_connectors::release_builder::SeedRequest =
                    serde_json::from_value(value.clone())
                        .map_err(|e| format!("{}: {e}", mandate.display()))?;
                // The seed is the last recorded state at which the canonical
                // market was delivered (the same check online conditioning
                // uses): a shutdown invalidates the book, so the final state
                // of a stopped session is not a market state.
                let mut live: Option<mm_core::engine::State> = None;
                let last = mm_core::engine::Engine::inspect_history(
                    wal,
                    cli.maximum_bytes,
                    mm_core::journal::TailPolicy::Strict,
                    |_, _, _, next| {
                        if mm_core::contracts::delivered(
                            next,
                            request.time_origin_ns,
                            next.clock_ns,
                            &request.support,
                            request.maximum_market_age_ns,
                        )
                        .is_ok()
                        {
                            live = Some(next.clone());
                        }
                        Ok(())
                    },
                )?;
                let state = live.ok_or("core WAL has no state with a delivered market")?;
                if state.config.contract.identity != last.config.contract.identity {
                    return Err("core WAL changed contract identity".into());
                }
                // The seed state precedes the WAL's end only by market
                // invalidation: account, ledger, orders and commands must be
                // the final ones, or the seed would be stale (refilter).
                let account = |s: &mm_core::engine::State| {
                    mm_core::joint::controller::fingerprint(&(
                        &s.ledger,
                        &s.orders,
                        &s.commands,
                        &s.health,
                    ))
                };
                if account(&state)? != account(&last)? {
                    return Err("account, orders or commands changed after the last delivered market state: the seed would be stale; refilter the lineage".into());
                }
                if state.config.contract.identity != config.binding.contract.identity {
                    return Err("core WAL belongs to another contract identity".into());
                }
                recorded_mark = state.official_mark.as_ref().map(|m| m.price_atoms);
                recorded_account = state
                    .health
                    .as_ref()
                    .map(mm_core::joint::generated::AccountResources::of);
                let (seed, catalog) =
                    exchange_connectors::release_builder::joint_seed_from_state(&request, &state)?;
                let joint = value
                    .get_mut("joint")
                    .and_then(serde_json::Value::as_object_mut)
                    .ok_or("mandate joint contract must be an object to receive the real seed")?;
                joint.insert(
                    "seed".into(),
                    serde_json::to_value(&seed).map_err(|e| e.to_string())?,
                );
                joint.insert(
                    "seed_catalog".into(),
                    serde_json::to_value(&catalog).map_err(|e| e.to_string())?,
                );
            }
            value
                .as_object_mut()
                .ok_or("mandate must be a JSON object")?
                .insert(
                    "contract".into(),
                    serde_json::to_value(&config.binding.contract).map_err(|e| e.to_string())?,
                );
            let mut generator: Generator =
                serde_json::from_value(value).map_err(|e| format!("{}: {e}", mandate.display()))?;
            if generator.sizing.is_some() {
                let mark = recorded_mark
                    .ok_or("a capital-sized mandate needs --core-wal: sizes are derived at the recorded official mark")?;
                exchange_connectors::release_builder::resolve_sizing(&mut generator, mark, recorded_account)?;
            }
            let capacity = generator.size()?;
            write_new_json(spec, &exchange_connectors::release_builder::training_spec(&generator)?)?;
            write_new_json(
                plan,
                &Plan {
                    qualification: None,
                    paired_qualification: Vec::new(),
                    paired_source_wal: None,
                    template: None,
                    holdout_fraction: generator.holdout_fraction,
                    hawkes: Some(exchange_connectors::release_builder::generated_hawkes_plan(
                        &generator,
                        *execution_latency_seconds,
                    )?),
                    generate: Some(generator),
                    diffusion: vec![],
                    mean_reverting: vec![],
                    latency: vec![],
                    observed: None,
                },
            )?;
            write_json(&mut std::io::stdout().lock(), &capacity)
        }
        #[cfg(feature = "offline-tools")]
        Mode::ScorePublicTrades { csv, csv_sha256, split_ms } => {
            let bytes = read_bounded(csv, cli.maximum_bytes)?;
            let report = exchange_connectors::prequential::public_trades::evaluate(
                &bytes, csv, &cli.symbol, csv_sha256, *split_ms,
            )?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        #[cfg(feature = "offline-tools")]
        Mode::ScorePublicBook {
            csv,
            csv_sha256,
            split_ms,
            rows,
        } => {
            use exchange_connectors::prequential::public_book::evaluate;
            let bytes = read_bounded(csv, cli.maximum_bytes)?;
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            let report = evaluate(&bytes, csv, &cli.symbol, csv_sha256, *split_ms, |row| {
                if *rows {
                    write_json_line(&mut out, row)?;
                }
                Ok(())
            })?;
            if *rows {
                out.flush().map_err(|e| e.to_string())
            } else {
                write_json(&mut out, &report)
            }
        }
        #[cfg(feature = "offline-tools")]
        Mode::ComparePrequential {
            model,
            baseline,
            split_ns,
            alpha,
        } => {
            let comparison = exchange_connectors::prequential::compare(
                model,
                baseline,
                *split_ns,
                *alpha,
                cli.maximum_bytes as u64,
            )?;
            write_json(&mut std::io::stdout().lock(), &comparison)
        }
        #[cfg(feature = "offline-tools")]
        Mode::ExportActionEvidence {
            wal,
            output,
            maturity_ns,
            tail_policy,
        } => {
            let dataset = exchange_connectors::action_evidence::export(
                wal,
                cli.maximum_bytes,
                (*tail_policy).into(),
                *maturity_ns,
            )?;
            write_new_json(output, &dataset)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "format": dataset.format,
                    "identified": dataset.observations.iter().filter(|row| row.identified).count(),
                    "observations": dataset.observations.len(),
                    "refused": dataset.refused,
                    "last_sequence": dataset.last_sequence,
                }),
            )
        }
        #[cfg(feature = "offline-tools")]
        Mode::ExportTraining {
            service,
            spec,
            evidence_wal,
            output,
            scratch,
            maximum_records,
        } => export_training(
            &cli,
            service,
            spec,
            evidence_wal,
            output,
            scratch,
            *maximum_records,
        ),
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
            use std::io::BufRead;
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
            let mut reader = std::io::BufReader::new(stream);
            let mut reply = Vec::new();
            std::io::Read::take(&mut reader, cli.maximum_bytes as u64 + 1)
                .read_until(b'\n', &mut reply)
                .map_err(|e| e.to_string())?;
            if reply.len() > cli.maximum_bytes {
                return Err("status response exceeds byte bound".into());
            }
            let value: serde_json::Value =
                serde_json::from_slice(&reply).map_err(|_| "invalid status response")?;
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
            interval_ms,
        } => {
            use std::io::{BufRead, Write};
            let mut stream =
                UnixStream::connect(socket).map_err(|e| format!("status socket connect: {e}"))?;
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .map_err(|e| e.to_string())?;
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .map_err(|e| e.to_string())?;
            let interval = Duration::from_millis(*interval_ms);
            let mut first = true;
            loop {
                if !first {
                    std::thread::sleep(interval);
                }
                first = false;
                stream
                    .write_all(b"{\"kind\":\"get_status\"}\n")
                    .map_err(|e| e.to_string())?;
                let mut reader = std::io::BufReader::new(&stream);
                let mut reply = Vec::new();
                match std::io::Read::take(&mut reader, cli.maximum_bytes as u64 + 1)
                    .read_until(b'\n', &mut reply)
                {
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("monitor: status read error: {e}; reconnecting...");
                        stream = UnixStream::connect(socket)
                            .map_err(|e| format!("status socket reconnect: {e}"))?;
                        stream
                            .set_read_timeout(Some(Duration::from_secs(5)))
                            .map_err(|e| e.to_string())?;
                        continue;
                    }
                }
                if reply.len() > cli.maximum_bytes {
                    return Err("status response exceeds byte bound".into());
                }
                let value: serde_json::Value =
                    serde_json::from_slice(&reply).map_err(|_| "invalid status response")?;
                if let Ok(status) = serde_json::from_value::<mm_core::status::Status>(
                    value
                        .get("status")
                        .cloned()
                        .unwrap_or(serde_json::Value::Null),
                ) {
                    print_monitor_panel(&status);
                } else {
                    eprintln!("monitor: unable to parse status snapshot");
                }
                print!(
                    "q: quit viewer · r: refresh · interval {} ms\n> ",
                    interval.as_millis()
                );
                std::io::stdout().flush().map_err(|e| e.to_string())?;
                let mut line = String::new();
                match std::io::stdin().read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let cmd = line.trim();
                        if cmd == "q" || cmd.is_empty() {
                            break;
                        }
                        if cmd == "r" {
                            first = true;
                        }
                    }
                    Err(_) => break,
                }
            }
            Ok(())
        }
        Mode::Incidents { runlog_dir } => {
            use std::fs;
            let entries = fs::read_dir(runlog_dir).map_err(|e| format!("runlog dir read: {e}"))?;
            let mut files: Vec<_> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.file_name().to_string_lossy().starts_with("runlog-"))
                .collect();
            files.sort_by_key(|e| e.file_name());
            for file in files.iter().rev().take(10) {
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
        Mode::LearnerEvidence { config, poll_seconds } => {
            let config = exchange_connectors::daemon::load(config, cli.maximum_bytes)?;
            if cli.venue != config.binding.venue || cli.environment != config.binding.environment
                || cli.symbol != config.binding.contract.identity.instrument {
                return Err("learner deployment identity mismatch".into());
            }
            // Three kinds of evidence, one learner: public market learning
            // needs no economic lifecycle; the joint lifecycle and the
            // own-order evidence checkpoint keep their own requirements.
            if config.public_learning.is_some() {
                exchange_connectors::model_lifecycle::public_learner::serve(&config, Duration::from_secs(*poll_seconds))
            } else if config.model_lifecycle.as_ref().is_some_and(|p| p.learner_directory.is_some()) {
                exchange_connectors::model_lifecycle::learner::serve(&config, Duration::from_secs(*poll_seconds))
            } else {
                exchange_connectors::model_lifecycle::evidence_checkpoint::serve(&config, Duration::from_secs(*poll_seconds))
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
                return write_json(&mut std::io::stdout().lock(), &serde_json::json!({
                    "validated": true,
                    "config_sha256": exchange_connectors::watchdog::configuration_hash(&config)?,
                    "instrument": config.binding.contract.identity.instrument,
                    "model_lifecycle_configured": config.model_lifecycle.is_some(),
                    "supplied_release": config.model_release.as_ref().map(|release| &release.artifact_hash),
                    "transport_enabled": false,
                    "account_observation": config.account_observation.is_some(),
                }));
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
            client_id,
            state_dir,
        } => {
            exchange_connectors::network::arm(state_dir)?;
            let client = Client::new(
                cli.venue,
                cli.environment,
                Duration::from_millis(cli.timeout_ms),
                cli.maximum_bytes,
            )?;
            // Preserve the exact unsigned request identity with the response;
            // credentials and signatures must never enter this evidence.
            let (wire, private) = client.query_wire(*query, &cli.symbol, client_id.as_deref())?;
            let credentials = if private {
                Some(Credentials::from_env(cli.venue)?)
            } else {
                None
            };
            let requested_ms = now_ms()?;
            let started = Instant::now();
            let r = client.query(
                *query,
                &cli.symbol,
                credentials.as_ref(),
                requested_ms,
                client_id.as_deref(),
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
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "schema":"mm-query-evidence-v1",
                    "venue":cli.venue,"environment":cli.environment,"symbol":cli.symbol,
                    "status":r.status,"counters":r.counters,"payload":payload,
                    "accepted":accepted,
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
        #[cfg(feature = "offline-tools")]
        Mode::ReplayDecision { core_wal, sequence, chain_hash, config, now_ns, deadline_seconds } => {
            let hash = mm_core::journal::parse_hex(chain_hash).ok_or("invalid Core chain hash")?;
            let started = std::time::Instant::now();
            let mut state = mm_core::engine::Engine::inspect_history_through(
                core_wal, cli.maximum_bytes, *sequence, hash, |_, _, _, _| Ok(()),
            )?;
            let replayed_ns = started.elapsed().as_nanos() as u64;
            let config: serde_json::Value = serde_json::from_slice(&read_bounded(config, cli.maximum_bytes)?)
                .map_err(|e| e.to_string())?;
            let mandate = &config["model_lifecycle"]["mandate"];
            let support: mm_core::contracts::SupportDomain = serde_json::from_value(mandate["support"].clone())
                .map_err(|e| format!("instance config support: {e}"))?;
            let maximum_market_age_ns = mandate["maximum_market_age_ns"].as_u64()
                .ok_or("instance config lacks maximum_market_age_ns")?;
            let artifact = state.continuous.clone().ok_or("no installed model at the cut")?;
            let received = mm_core::contracts::delivered(
                &state, artifact.time_origin_ns, *now_ns, &support, maximum_market_age_ns,
            )?;
            mm_core::joint::qvi::profile::reset();
            mm_core::joint::qvi::profile::reset_stages();
            let filter_started = std::time::Instant::now();
            // As the session does: the silence up to the decision first.
            if state.continuous_time.is_some_and(|last| last < received.time) {
                let flow_id = artifact.evidence_flow(&state, "wait");
                let coverage_complete = state.system_health.as_ref().is_some_and(|health| {
                    health.book.is_healthy(*now_ns) && health.trade.is_healthy(*now_ns)
                });
                state.apply_joint_evidence(&mm_core::input::JointFrame {
                    observation: mm_core::joint::belief_qvi::JointObservation::NoMessage {
                        receive_ns: *now_ns,
                        coverage_complete,
                    },
                    flow_id,
                    support: support.clone(),
                    maximum_market_age_ns,
                }, *now_ns)?;
            }
            let filter_ns = filter_started.elapsed().as_nanos() as u64;
            let decision_started = std::time::Instant::now();
            mm_core::joint::qvi::set_decision_deadline(
                deadline_seconds.map(|s| decision_started + std::time::Duration::from_secs_f64(s)),
            );
            let artifact = state.continuous.clone().ok_or("no installed model after the filter")?;
            let proposal = artifact.propose_observation(&state, &received, *now_ns);
            mm_core::joint::qvi::set_decision_deadline(None);
            let decision_ns = decision_started.elapsed().as_nanos() as u64;
            let report = serde_json::json!({
                "replay_ns": replayed_ns,
                "silence_filter_ns": filter_ns,
                "decision_ns": decision_ns,
                "outcome": if proposal.is_ok() { "proposal" } else { "refused" },
                "reason": proposal.as_ref().err(),
                "work": mm_core::joint::qvi::profile::take(),
                "stages": mm_core::joint::qvi::profile::take_stages(),
                "posterior_branches": state.continuous_joint.as_ref().map(|p| p.branches.len()),
                "compiled_rows": artifact.compiled_rows(),
                "frontier_rows": artifact.joint.law.frontier.len(),
            });
            println!("{}", serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?);
            Ok(())
        }
        #[cfg(feature = "offline-tools")]
        Mode::WalFirstFault { wal } => {
            const FOUND: &str = "first model fault found";
            let mut found = None;
            let replayed = mm_core::engine::Engine::inspect_history(
                wal,
                cli.maximum_bytes,
                mm_core::journal::TailPolicy::Strict,
                |sequence, before, event, after| {
                    if before.model_fault.is_none() && after.model_fault.is_some() {
                        let kind = serde_json::to_value(event)
                            .ok()
                            .and_then(|v| v.as_object().and_then(|o| o.keys().next().cloned()))
                            .unwrap_or_default();
                        found = Some(serde_json::json!({
                            "sequence": sequence,
                            "event": kind,
                            "fault": after.model_fault,
                            "clock_ns": after.clock_ns,
                        }));
                        return Err(FOUND.into());
                    }
                    Ok(())
                },
            );
            match (replayed, found) {
                (Err(reason), Some(report)) if reason == FOUND => write_json(&mut std::io::stdout().lock(), &report),
                (Ok(_), None) => write_json(&mut std::io::stdout().lock(), &serde_json::json!({"fault": null})),
                (Err(reason), _) => Err(reason),
                (Ok(_), Some(report)) => write_json(&mut std::io::stdout().lock(), &report),
            }
        }
        #[cfg(feature = "offline-tools")]
        Mode::WalVerify { wal, full_replay } => {
            let report =
                mm_core::engine::Engine::verify_offline(wal, cli.maximum_bytes, *full_replay)?;
            if report.instrument.as_ref().is_some_and(|i| *i != cli.symbol) {
                return Err("WAL identity mismatch".into());
            }
            write_json(&mut std::io::stdout().lock(), &report)?;
            if !report.resumable {
                return Err(
                    "core WAL cannot be resumed: no verified checkpoint and segments missing"
                        .into(),
                );
            }
            if !report.consistent {
                return Err(
                    "core WAL checkpoints disagree with each other or with a full replay".into(),
                );
            }
            Ok(())
        }
        #[cfg(feature = "offline-tools")]
        Mode::WalCheckpoint { wal, through } => {
            let written = mm_core::engine::Engine::write_checkpoint_offline_report(
                wal,
                cli.maximum_bytes,
                *through,
            )?;
            write_json(&mut std::io::stdout().lock(), &written)
        }
        #[cfg(feature = "offline-tools")]
        Mode::CompactLearning { dir } => {
            let report = exchange_connectors::learning_store::compact(dir)?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        #[cfg(feature = "offline-tools")]
        Mode::LearningReport { config, dir } => {
            let config = exchange_connectors::daemon::load(config, cli.maximum_bytes)?;
            let report = exchange_connectors::learning_report::report(
                &config.binding.contract,
                dir,
                &config.core_wal,
                config.maximum_record_bytes,
            )?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        #[cfg(feature = "offline-tools")]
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
        #[cfg(feature = "offline-tools")]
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
#[cfg(feature = "offline-tools")]
fn write_new_json(path: &PathBuf, value: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(|e| e.to_string())?;
    let mut file = create(path)?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())
}
#[cfg(feature = "offline-tools")]
#[allow(clippy::too_many_arguments)]
fn export_training(
    cli: &Cli,
    service_path: &PathBuf,
    spec: &PathBuf,
    evidence_wal: &PathBuf,
    output: &PathBuf,
    scratch: &PathBuf,
    maximum_records: Option<u64>,
) -> Result<()> {
    use exchange_connectors::{execution::Binding, training_export};
    let value: serde_json::Value =
        serde_json::from_slice(&read_bounded(service_path, cli.maximum_bytes)?)
            .map_err(|e| format!("{}: {e}", service_path.display()))?;
    let binding: Binding =
        serde_json::from_value(value["binding"].clone()).map_err(|e| e.to_string())?;
    let symbol = binding.contract.identity.instrument.clone();
    if binding.venue != cli.venue || symbol != cli.symbol {
        return Err("export-training CLI/service identity mismatch".into());
    }
    let core: mm_core::engine::Config =
        serde_json::from_value(value["core"].clone()).map_err(|e| e.to_string())?;
    let spec: training_export::Spec =
        serde_json::from_slice(&read_bounded(spec, cli.maximum_bytes)?)
            .map_err(|e| format!("{}: {e}", spec.display()))?;
    let mut exporter = training_export::Exporter::new(binding, core, spec, scratch)?;
    let inputs = training_export::replay_evidence_wal(
        &mut exporter,
        evidence_wal,
        cli.maximum_bytes,
        maximum_records,
    )?;
    let dataset = exporter.finish("evidence_wal", &symbol, inputs)?;
    let bytes = serde_json::to_vec(&dataset).map_err(|e| e.to_string())?;
    let mut file = create(output)?;
    file.write_all(&bytes).map_err(|e| e.to_string())?;
    file.sync_all().map_err(|e| e.to_string())?;
    write_json(
        &mut std::io::stdout().lock(),
        &serde_json::json!({
            "dataset_sha256": exchange_connectors::hash(&bytes),
            "bytes": bytes.len(),
            "sequences": dataset.sequences.len(),
            "records": dataset.sequences.iter().map(|s| s.received.len()).sum::<usize>(),
            "signatures": dataset.signatures,
            "breaks": dataset.breaks,
            "refused": dataset.refused,
        }),
    )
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
