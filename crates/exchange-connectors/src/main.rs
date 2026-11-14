use clap::{Parser, Subcommand};
use exchange_connectors::{
    Environment, Result, Venue,
    auth::Credentials,
    execution::Binding,
    market::MarketAdapter,
    rest::{Client, Query},
};
use serde::Serialize;
use std::{
    io::{BufRead, Write},
    path::PathBuf,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[derive(Parser)]
#[command(about = "Kraken Futures / Binance USD-M connections and deterministic replay")]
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
    /// A model release file to load before any core WAL is read (offline
    /// tools: wal-verify, wal-checkpoint, replay --wal): a core WAL names its
    /// installed release by hash only, so it is replayed only with the same
    /// release loaded. Requires --release-sha256.
    #[arg(long, global = true, requires = "release_sha256")]
    release: Option<PathBuf>,
    /// sha256 of the --release file's bytes (lower-case hex).
    #[arg(long, global = true, requires = "release")]
    release_sha256: Option<String>,
    /// Byte bound of the --release file.
    #[arg(long, global = true, default_value_t = exchange_connectors::daemon::DEFAULT_RELEASE_FILE_BYTES)]
    release_maximum_bytes: u64,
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
    /// Offline compile and pack a fixed model release; never authenticates or sends.
    BuildRelease {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Verify a fixed release without running the service: hashes, schema,
    /// support, provenance of every error term, and (unless
    /// `--structural-only`) a full rebuild from the release's own program
    /// and error inputs that must give the same artifact hash.
    VerifyRelease {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        structural_only: bool,
    },
    /// Offline: the queue-position bound of a two-sided quote-edge release
    /// (`release_template::compare_queue_bounds`): two releases of the same
    /// grid calibrated on the Front and the Back queue estimates. Writes the
    /// `belief_compression` evidence file (largest |V_front − V_back| over
    /// the released slices, and the nodes whose decisions differ) that
    /// `calibrate-edge-release --declared-error` reads.
    CompareQueueBounds {
        #[arg(long)]
        front: PathBuf,
        #[arg(long)]
        back: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// Independently fence and recover a failed owner into separate emergency WALs.
    Watchdog {
        #[arg(long)]
        config: PathBuf,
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
    /// Run a bounded offline job using the shared model implementation.
    Model {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Run the single-writer public/private evidence service until stop-file.
    Serve {
        #[arg(long)]
        config: PathBuf,
        #[arg(long)]
        resume: bool,
        /// Incomplete final WAL record on --resume: refuse, or quarantine and drop it.
        #[arg(long, value_enum, requires = "resume")]
        tail_policy: Option<TailPolicy>,
        #[arg(long)]
        seconds: Option<u64>,
    },
    /// Read-only startup account check of a Binance USDⓈ-M account against a
    /// service config (`account_check`): product, maker fee exactly 0,
    /// one-way, single-asset, isolated, auto-add margin off, and the API
    /// key's permissions. Five reads (exchangeInfo public; commissionRate,
    /// accountConfig, symbolConfig and the spot-host
    /// /sapi/v1/account/apiRestrictions signed with the key from
    /// BINANCE_API_KEY / BINANCE_API_SECRET); never writes. Prints the
    /// verdict as JSON, writes `account_check` run log events into the
    /// config's run log, and exits non-zero unless the account is eligible
    /// for new risk.
    AccountCheck {
        #[arg(long)]
        config: PathBuf,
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
    /// Collect bounded public or private WebSocket evidence, with bounded reconnects.
    Capture {
        #[arg(long)]
        output: PathBuf,
        #[arg(long, default_value_t = 60)]
        seconds: u64,
        #[arg(long, default_value_t = 3)]
        reconnects: u32,
        #[arg(long)]
        private: bool,
        /// Directory checked for, and receiving, compliance_halt.json.
        #[arg(long, default_value = ".")]
        state_dir: PathBuf,
    },
    /// Offline and read-only: verify a core WAL's hash chain and every
    /// checkpoint beside it, and print a JSON report. Exits non-zero when the
    /// state cannot be rebuilt or two rebuilds disagree.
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
    EvidenceReport {
        #[arg(long)]
        wal: PathBuf,
    },
    /// Offline: fit a release template's parameters on an exported dataset
    /// and write the `build-release` request (with a generated
    /// calibration_version bound to the dataset hash) and the fit report.
    CalibrateRelease {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        dataset: PathBuf,
        /// New file for the ReleaseBuild request.
        #[arg(long)]
        output: PathBuf,
        /// New file for the fit report.
        #[arg(long)]
        report: PathBuf,
        /// Adverse selection estimate (`markout-estimate --output`) for the
        /// plan's `adverse_selection` targets.
        #[arg(long)]
        adverse_selection: Option<PathBuf>,
    },
    /// Offline: adverse selection of hypothetical passive orders on a
    /// record_l2.py recording (decompressed ndjson, `-` for stdin): Kraken
    /// Futures (`--l2`), or Binance USD-M (`--l2` the `bn` file, `--market`
    /// the `bnm` file, through the production decoder). Writes the
    /// estimate, and the kernel's fee gate table naming the estimate file's
    /// sha256. Never connects or authenticates.
    MarkoutEstimate {
        /// `passive_replay::EstimatePlan`.
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        l2: PathBuf,
        /// Binance: the `/market` source file (aggTrade, markPrice).
        #[arg(long)]
        market: Option<PathBuf>,
        /// Binance: a `/public` recording file (`bn-*`) holding the book
        /// tickers of `--reference-symbol` (the same coin's USDT
        /// perpetual), merged by the recorder's receive clock as an
        /// external reference price.
        #[arg(long, requires = "reference_symbol")]
        reference_l2: Option<PathBuf>,
        #[arg(long, requires = "reference_l2")]
        reference_symbol: Option<String>,
        /// New file for the estimate.
        #[arg(long)]
        output: PathBuf,
        /// New file for the `core.fee_gate.adverse_selection` table.
        #[arg(long)]
        gate: PathBuf,
    },
    /// Offline: an estimate's scenario and gate cells (per-fill edge
    /// against the order price) checked on a control estimate sampled with
    /// the same plan on a later, disjoint replay.
    /// Offline: touch statistics, queue laws and the own-order delay prior
    /// of a recording (`release_calibration::queue_statistics`): the
    /// execution hidden states' input (`release_template::ExecutionInput`
    /// takes its `delays`).
    QueueStatistics {
        /// `release_calibration::QueueStatisticsOptions`.
        #[arg(long)]
        options: PathBuf,
        #[arg(long)]
        tick: f64,
        #[arg(long)]
        l2: PathBuf,
        #[arg(long)]
        market: Option<PathBuf>,
        #[arg(long)]
        output: PathBuf,
    },
    MarkoutValidate {
        #[arg(long)]
        estimate: PathBuf,
        #[arg(long)]
        control: PathBuf,
        #[arg(long, default_value_t = 0)]
        maker_fee_millibp: i64,
        #[arg(long, default_value_t = 100)]
        margin_millibp: i64,
        #[arg(long)]
        output: PathBuf,
    },
    /// Offline: fit the two-sided quote-edge release (`release_template`)
    /// on an export under its own contract (`--dataset`), the MarkPrice
    /// export of the same recording (`--mark-dataset`) and the adverse
    /// selection estimate of the same span, and write the `build-release`
    /// request and a report of every fitted number.
    CalibrateEdgeRelease {
        /// `release_template::TemplateInput`.
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        mark_dataset: PathBuf,
        #[arg(long)]
        estimate: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        report: PathBuf,
        /// An error evidence file (`estimate-action-restriction`, ...):
        /// its `term` is declared with its `bound_money`, the file's
        /// sha256 as evidence. Repeatable.
        #[arg(long)]
        declared_error: Vec<PathBuf>,
    },
    /// Offline: the action restriction error of a two-sided quote-edge
    /// release (`release_template::action_restriction`): the calibrated
    /// model solved with posts also `--behind` ticks behind the touch,
    /// against the released action set, on the release's grid. Writes the
    /// evidence file `calibrate-edge-release --declared-error` reads.
    EstimateActionRestriction {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        mark_dataset: PathBuf,
        #[arg(long)]
        estimate: PathBuf,
        #[arg(long, default_value = "1")]
        behind: Vec<i64>,
        #[arg(long)]
        output: PathBuf,
    },
    /// Offline: paired baselines on one record_l2.py recording (Kraken
    /// Futures `--l2`; Binance USD-M `--l2` bn and `--market` bnm):
    /// no-trade, fixed-spread, inventory-sensitive, the gated rule and the
    /// scenario-gated rule with one cost basis, under each queue model,
    /// with circular block bootstrap intervals of the paired differences.
    /// Hypothetical orders (no impact).
    PairedBaseline {
        /// `passive_replay::PairedOptions`.
        #[arg(long)]
        options: PathBuf,
        #[arg(long)]
        l2: PathBuf,
        #[arg(long)]
        market: Option<PathBuf>,
        /// Admission table (`markout-estimate --gate`) for the gated rule.
        #[arg(long)]
        gate: Option<PathBuf>,
        /// Estimate (`markout-estimate --output`) for the scenario-gated rule.
        #[arg(long)]
        estimate: Option<PathBuf>,
        /// A two-sided quote-edge release (`calibrate-edge-release`, then
        /// `build-release`): adds its own decision rule as released, with
        /// only its known error terms, and with no margin.
        #[arg(long)]
        release: Option<PathBuf>,
        /// Least ms between two release decisions in one execution state.
        #[arg(long, default_value_t = 100)]
        release_interval_ms: u64,
        /// Binance: a `/public` recording file (`bn-*`) holding the book
        /// tickers of `--reference-symbol` (the same coin's USDT
        /// perpetual), merged by the recorder's receive clock as an
        /// external reference price.
        #[arg(long, requires = "reference_symbol")]
        reference_l2: Option<PathBuf>,
        #[arg(long, requires = "reference_l2")]
        reference_symbol: Option<String>,
        #[arg(long)]
        output: PathBuf,
    },
    /// Offline closed loop (FINAL_SYSTEM_DESIGN 14.9-14.10, 16.4): a
    /// Binance recording (`--l2` bn, `--market` bnm, decompressed) through
    /// the production session and kernel holding `--release`, its commands
    /// executed by a simulated venue on the rebuilt book (latencies, queue
    /// front/back bounds, fees from `--options`, `sim_replay::Options`),
    /// fills and receipts back through the session; one wealth account for
    /// the release, no-trade and fixed-spread baselines, with paired block
    /// bootstrap intervals. Never connects or authenticates.
    SimReplay {
        #[arg(long)]
        service: PathBuf,
        #[arg(long)]
        release: Option<PathBuf>,
        /// Admission table naming the release's adverse-selection estimate.
        #[arg(long)]
        gate: Option<PathBuf>,
        #[arg(long)]
        options: PathBuf,
        #[arg(long)]
        l2: PathBuf,
        #[arg(long)]
        market: PathBuf,
        #[arg(long)]
        output: PathBuf,
        /// Scratch directory (must not exist) for the replay kernels' journals.
        #[arg(long)]
        scratch: PathBuf,
        /// New file: every run's commands, reports and decisions, one
        /// line each (`run<TAB>queue<TAB>event`), to locate the first
        /// divergence of two runs; sets `log_events`.
        #[arg(long)]
        events: Option<PathBuf>,
    },
    /// Offline: replay a public recording (an evidence WAL, or one
    /// record_l2.py source file as decompressed ndjson, `-` for stdin)
    /// through the session and write observed training sequences with each
    /// record's received features. Prints the dataset's sha256. Never
    /// connects or authenticates.
    ExportTraining {
        /// Service config whose `binding` and `core` the replay kernel uses.
        #[arg(long)]
        service: PathBuf,
        /// Export spec (`training_export::Spec`).
        #[arg(long)]
        spec: PathBuf,
        #[arg(long, conflicts_with = "l2", required_unless_present = "l2")]
        evidence_wal: Option<PathBuf>,
        #[arg(long)]
        l2: Option<PathBuf>,
        /// Binance: the recording's `/market` source file (`bnm`, aggTrade
        /// and markPrice); `--l2` is then the `bn` file.
        #[arg(long, requires = "l2")]
        market: Option<PathBuf>,
        /// Binance: a `/public` recording file (`bn-*`, the same one as
        /// `--l2` or a second read of it) holding the book tickers of
        /// `--reference-symbol` (the same coin's USDT perpetual), merged by
        /// the recorder's receive clock: they feed the `xdev` observation
        /// (`Session::reference_at`) as the live reference stream does.
        #[arg(long, requires_all = ["market", "reference_symbol"])]
        reference_l2: Option<PathBuf>,
        #[arg(long, requires = "reference_l2")]
        reference_symbol: Option<String>,
        /// New file for the dataset JSON.
        #[arg(long)]
        output: PathBuf,
        /// Scratch directory (must not exist) for the replay kernel's journal.
        #[arg(long)]
        scratch: PathBuf,
        #[arg(long)]
        maximum_records: Option<u64>,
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
        /// mean of live PF_XBTUSD evidence).
        #[arg(long, default_value_t = 265)]
        record_bytes: usize,
        #[arg(long, default_value_t = 3)]
        core_records_per_record: u32,
        /// Core payload filler bytes (0: frames of about 185 bytes; live
        /// PF_XBTUSD core frames average 177).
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
    /// Normalize archived public book evidence. Optional WAL receives canonical facts only.
    Replay {
        #[arg(long)]
        input: PathBuf,
        #[arg(long)]
        binding: PathBuf,
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        wal: Option<PathBuf>,
        #[arg(long, default_value_t = 20000)]
        maximum_levels: usize,
    },
}
use exchange_connectors::stream::Record;
fn now_ms() -> Result<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "system clock before epoch")?
            .as_millis(),
    )
    .map_err(|_| "system clock overflow".into())
}
/// Opens a recording (`-`: stdin) with its running sha256 and runs `f` on
/// the venue's replay feed; the inputs read are appended to `inputs`.
#[allow(clippy::too_many_arguments)]
fn with_feed<T>(
    venue: Venue,
    symbol: &str,
    tick: f64,
    units: Option<&exchange_connectors::Units>,
    l2: &PathBuf,
    market: Option<&PathBuf>,
    reference: Option<(&PathBuf, &str)>,
    inputs: &mut Vec<exchange_connectors::training_export::Input>,
    f: impl FnOnce(&mut dyn exchange_connectors::passive_replay::Feed) -> Result<T>,
) -> Result<T> {
    use exchange_connectors::{passive_replay, training_export::Hashed};
    let open = |p: &PathBuf| -> Result<Box<dyn std::io::Read>> {
        Ok(if p.as_os_str() == "-" {
            Box::new(std::io::stdin().lock())
        } else {
            Box::new(std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?)
        })
    };
    let mut public = Hashed::new(open(l2)?);
    let result = match venue {
        Venue::Kraken => {
            if market.is_some() || reference.is_some() {
                return Err("--market and --reference-l2 are Binance inputs".into());
            }
            let mut feed = passive_replay::KrakenFeed::new(
                std::io::BufReader::with_capacity(1 << 20, &mut public),
                symbol,
                tick,
            )?;
            f(&mut feed)
        }
        Venue::Binance => {
            let market = market.ok_or("Binance replay needs --market (the bnm file)")?;
            let units = units.ok_or("Binance replay needs the instrument units")?;
            let mut other = Hashed::new(open(market)?);
            let mut referenced = reference
                .map(|(p, _)| Ok::<_, String>(Hashed::new(open(p)?)))
                .transpose()?;
            let r = {
                let mut feed = passive_replay::BinanceFeed::new(
                    std::io::BufReader::with_capacity(1 << 20, &mut public),
                    std::io::BufReader::with_capacity(1 << 20, &mut other),
                    symbol,
                    units.clone(),
                )?;
                match (&mut referenced, reference) {
                    (Some(hashed), Some((_, reference_symbol))) => {
                        let lines = passive_replay::ReferenceLines::new(
                            std::io::BufReader::with_capacity(1 << 20, hashed),
                            reference_symbol,
                        );
                        let mut merged = passive_replay::ReferencedFeed::new(&mut feed, lines);
                        f(&mut merged)
                    }
                    _ => f(&mut feed),
                }
            };
            inputs.push(other.finish(&market.display().to_string()));
            if let (Some(hashed), Some((p, _))) = (referenced, reference) {
                inputs.push(hashed.finish(&p.display().to_string()));
            }
            r
        }
    };
    inputs.insert(0, public.finish(&l2.display().to_string()));
    result
}
fn write_json(out: &mut impl Write, value: &impl Serialize) -> Result<()> {
    serde_json::to_writer(&mut *out, value).map_err(|e| e.to_string())?;
    out.write_all(b"\n").map_err(|e| e.to_string())?;
    out.flush().map_err(|e| e.to_string())
}
fn create(path: &PathBuf) -> Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| e.to_string())
}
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
    exchange_connectors::validate_symbol(&cli.symbol)?;
    if let (Some(path), Some(sha256)) = (&cli.release, &cli.release_sha256) {
        let release = exchange_connectors::daemon::load_release_file(
            &exchange_connectors::daemon::ReleaseFile {
                path: path.clone(),
                sha256: sha256.clone(),
                maximum_bytes: cli.release_maximum_bytes,
            },
        )?;
        mm_core::joint::qvi_runtime::register_release_artifact(release.artifact.clone())?;
    }
    match &cli.command {
        Mode::BuildRelease { input, output } => {
            let bytes = read_bounded(input, cli.maximum_bytes)?;
            let request: exchange_connectors::observation_bridge::ReleaseBuild =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            write_json(&mut create(output)?, &request.build()?)
        }
        Mode::CompareQueueBounds {
            front,
            back,
            output,
        } => {
            let load =
                |p: &PathBuf| -> Result<exchange_connectors::observation_bridge::ModelRelease> {
                    serde_json::from_slice(&read_bounded(p, cli.maximum_bytes)?)
                        .map_err(|e| e.to_string())
                };
            let (f, b) = (load(front)?, load(back)?);
            let mut evidence = exchange_connectors::release_template::compare_queue_bounds(&f, &b)?;
            evidence["front_release"] = f.artifact_hash.clone().into();
            evidence["back_release"] = b.artifact_hash.clone().into();
            write_json(&mut create(output)?, &evidence)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({"bound_money": evidence["bound_money"],
                    "unidentified": evidence["unidentified_nodes"].as_array().map_or(0, Vec::len)}),
            )
        }
        Mode::VerifyRelease {
            input,
            structural_only,
        } => {
            let bytes = read_bounded(input, cli.maximum_bytes)?;
            let release: exchange_connectors::observation_bridge::ModelRelease =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let started = std::time::Instant::now();
            if *structural_only {
                release.validate()?;
            } else {
                release.verify_rebuild()?;
            }
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({"validated": true, "rebuilt": !structural_only,
                    "seconds": started.elapsed().as_secs_f64(),
                    "artifact_hash": release.artifact_hash,
                    "unknown_error_terms": release.artifact.unknown_value_errors()}),
            )
        }
        Mode::Watchdog {
            config,
            emergency_wal,
            emergency_evidence,
            maximum_source_records,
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
        Mode::Model { input, output } => {
            use std::io::Read;
            let mut bytes = Vec::new();
            std::fs::File::open(input)
                .map_err(|e| e.to_string())?
                .take(cli.maximum_bytes as u64 + 1)
                .read_to_end(&mut bytes)
                .map_err(|e| e.to_string())?;
            if bytes.len() > cli.maximum_bytes {
                return Err("model input exceeds byte bound".into());
            }
            let job: mm_core::joint::job::Job =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            let result = job.run()?;
            if let Some(path) = output {
                write_json(&mut create(path)?, &result)
            } else {
                write_json(&mut std::io::stdout().lock(), &result)
            }
        }
        Mode::Serve {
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
            let report = exchange_connectors::daemon::run(
                config,
                *resume,
                seconds.map(Duration::from_secs),
            )?;
            write_json(&mut std::io::stdout().lock(), &report)
        }
        Mode::AccountCheck { config } => {
            let config = exchange_connectors::daemon::load(config, cli.maximum_bytes)?;
            config.validate()?;
            if config.binding.venue != cli.venue
                || config.binding.environment != cli.environment
                || config.binding.contract.identity.instrument != cli.symbol
            {
                return Err("account-check identity differs from the config".into());
            }
            let state_dir = config
                .core_wal
                .parent()
                .ok_or("config core_wal has no directory")?
                .to_path_buf();
            exchange_connectors::network::arm(&state_dir)?;
            let client = Client::new(
                cli.venue,
                cli.environment,
                Duration::from_millis(cli.timeout_ms),
                cli.maximum_bytes,
            )?;
            let credentials = Credentials::from_env(cli.venue)?;
            let read = |query: Query| -> std::result::Result<Vec<u8>, String> {
                let signed = client.query_wire(query, &cli.symbol, None)?.1;
                let r = client.query(
                    query,
                    &cli.symbol,
                    signed.then_some(&credentials),
                    now_ms()?,
                    None,
                )?;
                if (200..300).contains(&r.status) {
                    Ok(r.body)
                } else {
                    Err(format!("HTTP {}", r.status))
                }
            };
            let (info, commission, account, symbol, key) = (
                read(Query::Instruments),
                read(Query::Commission),
                read(Query::AccountConfig),
                read(Query::SymbolConfig),
                read(Query::ApiRestrictions),
            );
            let readiness = exchange_connectors::account_check::evaluate(
                &config.binding,
                &exchange_connectors::account_check::Inputs {
                    exchange_info: info.as_deref().map_err(String::clone),
                    commission: commission.as_deref().map_err(String::clone),
                    account_config: account.as_deref().map_err(String::clone),
                    symbol_config: symbol.as_deref().map_err(String::clone),
                    api_restrictions: key.as_deref().map_err(String::clone),
                },
                config.execution.is_some(),
                config.account_check.as_ref().and_then(|c| c.key.as_ref()),
            )?;
            let (runlog, guard) = exchange_connectors::runlog::open(
                config.runlog.as_ref(),
                std::time::Instant::now(),
                0,
                &exchange_connectors::hash(&serde_json::to_vec(&config).unwrap_or_default()),
                &[("account_check", 1)],
            );
            exchange_connectors::account_check::log(&runlog, &readiness);
            drop(runlog);
            drop(guard);
            write_json(&mut std::io::stdout().lock(), &readiness)?;
            if !readiness.eligible_for_new_risk {
                return Err("account not eligible for new risk (see the items)".into());
            }
            Ok(())
        }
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
            // Public reads (instruments, book, mark, server time) never load
            // credentials; the wire table says which queries are signed.
            let credentials = if client
                .query_wire(*query, &cli.symbol, client_id.as_deref())?
                .1
            {
                Some(Credentials::from_env(cli.venue)?)
            } else {
                None
            };
            let r = client.query(
                *query,
                &cli.symbol,
                credentials.as_ref(),
                now_ms()?,
                client_id.as_deref(),
            )?;
            let payload: serde_json::Value =
                serde_json::from_slice(&r.body).map_err(|_| "non-JSON REST response")?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({"venue":cli.venue,"environment":cli.environment,"status":r.status,"counters":r.counters,"payload":payload}),
            )?;
            if !(200..300).contains(&r.status)
                || payload.get("error").is_some()
                || payload["result"] == "error"
            {
                return Err("REST query rejected".into());
            }
            Ok(())
        }
        Mode::Capture {
            output,
            seconds,
            reconnects,
            private,
            state_dir,
        } => {
            exchange_connectors::network::arm(state_dir)?;
            capture(&cli, output, *seconds, *reconnects, *private)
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
        Mode::WalCheckpoint { wal, through } => {
            let written = mm_core::engine::Engine::write_checkpoint_offline_report(
                wal,
                cli.maximum_bytes,
                *through,
            )?;
            write_json(&mut std::io::stdout().lock(), &written)
        }
        Mode::MarkoutEstimate {
            plan,
            l2,
            market,
            reference_l2,
            reference_symbol,
            output,
            gate,
        } => {
            use exchange_connectors::passive_replay;
            let plan: passive_replay::EstimatePlan =
                serde_json::from_slice(&read_bounded(plan, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            if plan.sampling.symbol != cli.symbol {
                return Err("plan symbol differs from --symbol".into());
            }
            let mut inputs = Vec::new();
            let mut estimate = with_feed(
                cli.venue,
                &plan.sampling.symbol,
                plan.sampling.tick,
                plan.sampling.units.as_ref(),
                l2,
                market.as_ref(),
                reference_l2.as_ref().zip(reference_symbol.as_deref()),
                &mut inputs,
                |feed| passive_replay::estimate_feed(feed, &plan).map(|x| x.0),
            )?;
            estimate.inputs = inputs;
            let bytes = serde_json::to_vec_pretty(&estimate).map_err(|e| e.to_string())?;
            std::io::Write::write_all(&mut create(output)?, &bytes).map_err(|e| e.to_string())?;
            let table = passive_replay::gate_of(&bytes)?;
            write_json(&mut create(gate)?, &table)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "estimate_sha256": table.estimate_sha256,
                    "samples": estimate.sampling.samples,
                    "gate_cells": table.cells.len(),
                }),
            )
        }
        Mode::QueueStatistics {
            options,
            tick,
            l2,
            market,
            output,
        } => {
            use exchange_connectors::release_calibration;
            let options: release_calibration::QueueStatisticsOptions =
                serde_json::from_slice(&read_bounded(options, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let units = options.units.clone();
            let mut inputs = Vec::new();
            let stats = with_feed(
                cli.venue,
                &cli.symbol,
                *tick,
                units.as_ref(),
                l2,
                market.as_ref(),
                None,
                &mut inputs,
                |feed| release_calibration::queue_statistics(feed, &options),
            )?;
            write_json(&mut create(output)?, &stats)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "delay_samples": stats.delay_samples,
                    "negative_delays": stats.negative_delays,
                    "inputs": inputs,
                }),
            )
        }
        Mode::MarkoutValidate {
            estimate,
            control,
            maker_fee_millibp,
            margin_millibp,
            output,
        } => {
            let v = exchange_connectors::passive_replay::validate(
                &std::fs::read(estimate).map_err(|e| e.to_string())?,
                &std::fs::read(control).map_err(|e| e.to_string())?,
                *maker_fee_millibp,
                *margin_millibp,
            )?;
            write_json(&mut create(output)?, &v)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "scenario_cells_with_bound": v.cells.len(),
                    "estimate_positive": v.estimate_positive,
                    "estimate_and_control_positive": v.estimate_and_control_positive,
                    "estimate_and_control_lower_positive": v.estimate_and_control_lower_positive,
                }),
            )
        }
        Mode::EstimateActionRestriction {
            input,
            dataset,
            mark_dataset,
            estimate,
            behind,
            output,
        } => {
            use exchange_connectors::release_template;
            let input: release_template::TemplateInput =
                serde_json::from_slice(&read_bounded(input, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let read = |p: &PathBuf| std::fs::read(p).map_err(|e| e.to_string());
            let mut evidence = release_template::action_restriction(
                &input,
                &read(dataset)?,
                &read(mark_dataset)?,
                &read(estimate)?,
                behind,
            )?;
            evidence["command"] = serde_json::json!(std::env::args().collect::<Vec<_>>());
            write_json(&mut create(output)?, &evidence)?;
            write_json(&mut std::io::stdout().lock(), &evidence)
        }
        Mode::CalibrateEdgeRelease {
            input,
            dataset,
            mark_dataset,
            estimate,
            output,
            report,
            declared_error,
        } => {
            use exchange_connectors::release_template;
            let mut input: release_template::TemplateInput =
                serde_json::from_slice(&read_bounded(input, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let read = |p: &PathBuf| std::fs::read(p).map_err(|e| e.to_string());
            for path in declared_error {
                let bytes = read(path)?;
                let evidence: serde_json::Value =
                    serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                let money = evidence["bound_money"]
                    .as_f64()
                    .ok_or("error evidence without bound_money")?;
                let declared = mm_core::joint::compile::Estimate::Declared(
                    mm_core::joint::compile::DeclaredBound {
                        money,
                        evidence_sha256: exchange_connectors::passive_replay::sha256_hex(&bytes),
                        description: format!(
                            "{}: {}",
                            path.file_name()
                                .map_or(String::new(), |n| n.to_string_lossy().into()),
                            evidence["expansion"]
                                .as_str()
                                .or(evidence["description"].as_str())
                                .unwrap_or("")
                        ),
                    },
                );
                if let Some(nodes) = evidence["unidentified_nodes"].as_array() {
                    input.errors.identification = Some(mm_core::joint::compile::Identification {
                        unidentified_nodes: nodes
                            .iter()
                            .map(|n| n.as_u64().map(|n| n as usize).ok_or("bad node index"))
                            .collect::<std::result::Result<_, _>>()?,
                        evidence_sha256: exchange_connectors::passive_replay::sha256_hex(&bytes),
                    });
                }
                let slot = match evidence["term"].as_str() {
                    Some("action_restriction") => &mut input.errors.action_restriction,
                    Some("belief_compression") => &mut input.errors.belief_compression,
                    Some("structural") => &mut input.errors.structural,
                    _ => return Err("error evidence names no declarable term".into()),
                };
                *slot = declared;
            }
            let (build, fitted) = release_template::calibrate(
                &input,
                &read(dataset)?,
                &read(mark_dataset)?,
                &read(estimate)?,
            )?;
            write_json(&mut create(output)?, &build)?;
            write_json(&mut create(report)?, &fitted)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "calibration_version": fitted.calibration_version,
                    "modes": fitted.modes,
                    "fitted": fitted.fitted,
                }),
            )
        }
        Mode::PairedBaseline {
            options,
            l2,
            market,
            gate,
            estimate,
            release,
            release_interval_ms,
            reference_l2,
            reference_symbol,
            output,
        } => {
            use exchange_connectors::passive_replay::{self, Strategy};
            let options: passive_replay::PairedOptions =
                serde_json::from_slice(&read_bounded(options, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let table: Option<mm_core::joint::adverse_selection::GateTable> = gate
                .as_ref()
                .map(|g| {
                    serde_json::from_slice(&read_bounded(g, cli.maximum_bytes)?)
                        .map_err(|e| e.to_string())
                })
                .transpose()?;
            let scenario = estimate
                .as_ref()
                .map(|p| {
                    passive_replay::ScenarioTable::of(&std::fs::read(p).map_err(|e| e.to_string())?)
                })
                .transpose()?;
            if options.symbol != cli.symbol {
                return Err("options symbol differs from --symbol".into());
            }
            let mut strategies = vec![
                Strategy::NoTrade,
                Strategy::FixedSpread,
                Strategy::InventorySensitive,
            ];
            if table.is_some() {
                strategies.push(Strategy::Gated);
            }
            if scenario.is_some() {
                strategies.push(Strategy::ScenarioGated);
            }
            let release: Option<exchange_connectors::observation_bridge::ModelRelease> = release
                .as_ref()
                .map(|p| {
                    serde_json::from_slice(&std::fs::read(p).map_err(|e| e.to_string())?)
                        .map_err(|e| e.to_string())
                })
                .transpose()?;
            if let Some(r) = &release {
                r.validate()?;
                strategies.extend([
                    Strategy::Release,
                    Strategy::ReleaseKnownTerms,
                    Strategy::ReleaseNoMargin,
                ]);
            }
            let decider = release
                .as_ref()
                .map(|r| passive_replay::ReleaseDecider::new(r, *release_interval_ms))
                .transpose()?;
            let mut inputs = Vec::new();
            let report = with_feed(
                cli.venue,
                &options.symbol,
                options.tick,
                options.units.as_ref(),
                l2,
                market.as_ref(),
                reference_l2.as_ref().zip(reference_symbol.as_deref()),
                &mut inputs,
                |feed| {
                    passive_replay::paired_feed_with(
                        feed,
                        &options,
                        &strategies,
                        table.as_ref(),
                        scenario.as_ref(),
                        decider.as_ref(),
                    )
                },
            )?;
            write_json(
                &mut create(output)?,
                &serde_json::json!({"inputs": inputs, "options": options, "report": report,
                    "release_artifact_hash": release.as_ref().map(|r| r.artifact_hash.clone()),
                    "gate_sha256": table.as_ref().map(|t| t.estimate_sha256.clone()),
                    "scenario_estimate_sha256": scenario.as_ref().map(|s| s.estimate_sha256.clone())}),
            )?;
            Ok(())
        }
        Mode::CalibrateRelease {
            plan,
            dataset,
            output,
            report,
            adverse_selection,
        } => {
            let plan: exchange_connectors::release_calibration::Plan =
                serde_json::from_slice(&read_bounded(plan, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let bytes = std::fs::read(dataset).map_err(|e| e.to_string())?;
            let estimate = adverse_selection
                .as_ref()
                .map(|p| std::fs::read(p).map_err(|e| e.to_string()))
                .transpose()?;
            let (build, fitted) = exchange_connectors::release_calibration::calibrate_with(
                &plan,
                &bytes,
                estimate.as_deref(),
            )?;
            write_json(&mut create(output)?, &build)?;
            write_json(&mut create(report)?, &fitted)?;
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "calibration_version": fitted.calibration_version,
                    "dataset_sha256": fitted.dataset_sha256,
                    "no_data": fitted.no_data,
                }),
            )
        }
        Mode::SimReplay {
            service,
            release,
            gate,
            options,
            l2,
            market,
            output,
            scratch,
            events,
        } => {
            use exchange_connectors::{sim_replay, training_export as export};
            if cli.venue != Venue::Binance {
                return Err("sim-replay reads Binance recordings".into());
            }
            let service: serde_json::Value =
                serde_json::from_slice(&read_bounded(service, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let binding: Binding =
                serde_json::from_value(service["binding"].clone()).map_err(|e| e.to_string())?;
            if binding.contract.identity.instrument != cli.symbol {
                return Err("sim-replay CLI/config symbol mismatch".into());
            }
            let core: mm_core::engine::Config =
                serde_json::from_value(service["core"].clone()).map_err(|e| e.to_string())?;
            let mut options: sim_replay::Options =
                serde_json::from_slice(&read_bounded(options, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            options.log_events |= events.is_some();
            let release_bytes = release
                .as_ref()
                .map(|p| std::fs::read(p).map_err(|e| e.to_string()))
                .transpose()?;
            let release_sha256 = release_bytes
                .as_deref()
                .map(exchange_connectors::passive_replay::sha256_hex);
            let release: Option<exchange_connectors::observation_bridge::ModelRelease> =
                release_bytes
                    .as_deref()
                    .map(|b| serde_json::from_slice(b).map_err(|e| e.to_string()))
                    .transpose()?;
            let gate: Option<mm_core::joint::adverse_selection::GateTable> = gate
                .as_ref()
                .map(|g| {
                    serde_json::from_slice(&read_bounded(g, cli.maximum_bytes)?)
                        .map_err(|e| e.to_string())
                })
                .transpose()?;
            let mut public = export::Hashed::new(
                std::fs::File::open(l2).map_err(|e| format!("{}: {e}", l2.display()))?,
            );
            let mut market_in = export::Hashed::new(
                std::fs::File::open(market).map_err(|e| format!("{}: {e}", market.display()))?,
            );
            let started = Instant::now();
            let report = sim_replay::run(
                binding,
                core,
                release,
                gate,
                options,
                std::io::BufReader::with_capacity(1 << 20, &mut public),
                std::io::BufReader::with_capacity(1 << 20, &mut market_in),
                &cli.symbol,
                scratch,
            )?;
            if let Some(path) = events {
                let mut out = std::io::BufWriter::new(create(path)?);
                for run in &report.runs {
                    for line in &run.events_log {
                        writeln!(out, "{}\t{:?}\t{line}", run.strategy, run.queue)
                            .map_err(|e| e.to_string())?;
                    }
                }
                out.flush().map_err(|e| e.to_string())?;
            }
            let inputs = vec![
                public.finish(&l2.display().to_string()),
                market_in.finish(&market.display().to_string()),
            ];
            write_json(
                &mut create(output)?,
                &serde_json::json!({"inputs": inputs, "release_sha256": release_sha256,
                    "seconds": started.elapsed().as_secs_f64(), "report": report}),
            )?;
            Ok(())
        }
        Mode::ExportTraining {
            service,
            spec,
            evidence_wal,
            l2,
            market,
            reference_l2,
            reference_symbol,
            output,
            scratch,
            maximum_records,
        } => {
            use exchange_connectors::training_export as export;
            let service: serde_json::Value =
                serde_json::from_slice(&read_bounded(service, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let binding: exchange_connectors::execution::Binding =
                serde_json::from_value(service["binding"].clone()).map_err(|e| e.to_string())?;
            if binding.venue != cli.venue
                || binding.environment != cli.environment
                || binding.contract.identity.instrument != cli.symbol
            {
                return Err("export CLI/config identity mismatch".into());
            }
            let core: mm_core::engine::Config =
                serde_json::from_value(service["core"].clone()).map_err(|e| e.to_string())?;
            let spec: export::Spec =
                serde_json::from_slice(&read_bounded(spec, cli.maximum_bytes)?)
                    .map_err(|e| e.to_string())?;
            let mut exporter = export::Exporter::new(binding, core, spec, scratch)?;
            let (kind, inputs) = if let Some(wal) = evidence_wal {
                let inputs = export::replay_evidence_wal(
                    &mut exporter,
                    wal,
                    cli.maximum_bytes,
                    *maximum_records,
                )?;
                ("evidence_wal", inputs)
            } else {
                let path = l2.as_ref().ok_or("--l2 or --evidence-wal required")?;
                let name = path.display().to_string();
                let input: Box<dyn std::io::Read> = if name == "-" {
                    Box::new(std::io::stdin().lock())
                } else {
                    Box::new(std::fs::File::open(path).map_err(|e| format!("{name}: {e}"))?)
                };
                let mut hashed = export::Hashed::new(input);
                if cli.venue == Venue::Binance {
                    let other = market
                        .as_ref()
                        .ok_or("a Binance recording needs --market (the bnm file)")?;
                    let mut market_hashed = export::Hashed::new(
                        std::fs::File::open(other)
                            .map_err(|e| format!("{}: {e}", other.display()))?,
                    );
                    let reference_file = match reference_l2 {
                        Some(p) => Some(export::Hashed::new(
                            std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?,
                        )),
                        None => None,
                    };
                    let mut reference_file = reference_file;
                    let reference = match (&mut reference_file, reference_symbol) {
                        (Some(file), Some(symbol)) => Some((
                            exchange_connectors::binance_recording::ReferenceTickers::new(
                                std::io::BufReader::with_capacity(1 << 20, file),
                                symbol,
                            ),
                            symbol.as_str(),
                        )),
                        _ => None,
                    };
                    let report = export::replay_binance_with_reference(
                        &mut exporter,
                        std::io::BufReader::with_capacity(1 << 20, &mut hashed),
                        std::io::BufReader::with_capacity(1 << 20, &mut market_hashed),
                        &cli.symbol,
                        reference,
                        *maximum_records,
                    )?;
                    eprintln!(
                        "{}",
                        serde_json::to_string(&report).map_err(|e| e.to_string())?
                    );
                    let mut inputs = vec![
                        hashed.finish(&name),
                        market_hashed.finish(&other.display().to_string()),
                    ];
                    if let (Some(file), Some(p)) = (reference_file, reference_l2) {
                        inputs.push(file.finish(&p.display().to_string()));
                    }
                    ("binance_l2_recording", inputs)
                } else {
                    if market.is_some() {
                        return Err("--market is a Binance input".into());
                    }
                    export::replay_l2(
                        &mut exporter,
                        std::io::BufReader::new(&mut hashed),
                        &cli.symbol,
                        *maximum_records,
                    )?;
                    ("l2_recording", vec![hashed.finish(&name)])
                }
            };
            let dataset = exporter.finish(kind, &cli.symbol, inputs)?;
            let bytes = serde_json::to_vec(&dataset).map_err(|e| e.to_string())?;
            let mut file = create(output)?;
            file.write_all(&bytes).map_err(|e| e.to_string())?;
            file.sync_all().map_err(|e| e.to_string())?;
            let digest: [u8; 32] = <sha2::Sha256 as sha2::Digest>::digest(&bytes).into();
            write_json(
                &mut std::io::stdout().lock(),
                &serde_json::json!({
                    "dataset_sha256": mm_core::journal::hex(&digest),
                    "bytes": bytes.len(),
                    "sequences": dataset.sequences.len(),
                    "records": dataset.sequences.iter().map(|s| s.received.len()).sum::<usize>(),
                    "replayed": dataset.replayed,
                    "signatures": dataset.signatures,
                    "breaks": dataset.breaks,
                    "refused": dataset.refused,
                }),
            )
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
        Mode::Replay {
            input,
            binding,
            output,
            wal,
            maximum_levels,
        } => {
            let b: Binding =
                serde_json::from_slice(&std::fs::read(binding).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            b.validate()?;
            if b.venue != cli.venue
                || b.environment != cli.environment
                || b.contract.identity.instrument != cli.symbol
            {
                return Err("replay identity mismatch".into());
            }
            let mut adapter = MarketAdapter::new(
                b.venue,
                b.contract.identity.clone(),
                b.contract.units().clone(),
                *maximum_levels,
            )?;
            let mut engine = wal
                .as_ref()
                .map(|p| mm_core::engine::Engine::resume(p, cli.maximum_bytes))
                .transpose()?;
            if let Some(e) = &engine {
                b.check_state(e.state())?;
                adapter.seed_sequence(
                    e.state()
                        .source_sequences
                        .get("public_book")
                        .map_or(0, |v| v.0),
                    e.state().book.epoch,
                );
            }
            let mut out = create(output)?;
            let mut reader =
                std::io::BufReader::new(std::fs::File::open(input).map_err(|e| e.to_string())?);
            let mut line = Vec::new();
            loop {
                line.clear();
                let n = std::io::Read::take(&mut reader, (cli.maximum_bytes as u64) + 1)
                    .read_until(b'\n', &mut line)
                    .map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                if n > cli.maximum_bytes {
                    return Err("archive record exceeds bound".into());
                }
                let r: Record = serde_json::from_slice(&line).map_err(|e| e.to_string())?;
                if r.venue != b.venue || r.environment != b.environment || r.symbol != cli.symbol {
                    return Err("foreign archive record".into());
                }
                if r.kind == "disconnect" {
                    adapter.disconnect();
                    if let Some(e) = &mut engine {
                        e.apply(mm_core::engine::Event::BookInvalid {
                            reason: "archive_disconnect".into(),
                        })?;
                    }
                    continue;
                }
                if r.kind != "public" {
                    continue;
                }
                let raw = if let Some(raw) = r.raw {
                    if serde_json::from_str::<serde_json::Value>(&raw)
                        .map_err(|_| "invalid archived raw frame")?
                        != r.payload
                    {
                        return Err("archive payload/raw mismatch".into());
                    }
                    raw.into_bytes()
                } else {
                    serde_json::to_vec(&r.payload).map_err(|e| e.to_string())?
                };
                if let Some(frame) = adapter.decode(&raw, r.receive_ns)? {
                    if let Some(e) = &mut engine {
                        e.apply(mm_core::engine::Event::EvidenceFrame(Box::new(
                            frame.clone(),
                        )))?;
                    }
                    write_json(&mut out, &frame)?;
                }
            }
            Ok(())
        }
    }
}
fn capture(cli: &Cli, path: &PathBuf, seconds: u64, reconnects: u32, private: bool) -> Result<()> {
    if seconds == 0 {
        return Err("capture duration must be positive".into());
    }
    let mut out = create(path)?;
    exchange_connectors::stream::run(
        exchange_connectors::stream::Options {
            broker: None,
            gate: None,
            venue: cli.venue,
            environment: cli.environment,
            symbol: cli.symbol.clone(),
            timeout_ms: cli.timeout_ms,
            maximum_bytes: cli.maximum_bytes,
            duration: Some(Duration::from_secs(seconds)),
            reconnects,
            private,
            reference: false,
            origin: Instant::now(),
            base_ns: 0,
            restart: Default::default(),
            overload: Default::default(),
            stop: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            tuning: Default::default(),
        },
        |record| write_json(&mut out, &record),
    )
}
