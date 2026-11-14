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
    engine::{CheckpointPolicy, Config, Engine, Event, WAL_BUDGET_HALT},
    journal::{ArchiveLimit, Class, GroupCommit, Journal, TailPolicy, TornTail},
};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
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
    /// The release in its own file, named by sha256 ([`ReleaseFile`]):
    /// [`load`] reads it under its own byte bound, checks the hash and
    /// fills `model_release`. The service config then stays small
    /// whatever the size of the value function. Exclusive with an inline
    /// `model_release`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_release_file: Option<ReleaseFile>,
    #[serde(default = "default_wal_bytes")]
    pub maximum_core_wal_bytes: u64,
    #[serde(default = "default_wal_bytes")]
    pub maximum_evidence_wal_bytes: u64,
    /// Distance below `maximum_core_wal_bytes` at which the core stops
    /// admitting risk and latches `wal_budget`. Default: one eighth.
    #[serde(default)]
    pub core_wal_soft_bytes: Option<u64>,
    /// Final core WAL bytes kept for cancel/reduce/reconciliation/halt
    /// records. Default: one sixteenth.
    #[serde(default)]
    pub core_wal_reserved_bytes: Option<u64>,
    /// `strict` (default) refuses a WAL with an incomplete final record;
    /// `repair_torn` quarantines and drops that one record on resume.
    #[serde(default)]
    pub wal_tail_policy: TailPolicy,
    /// Group commit of public observation records in both WALs.
    #[serde(default)]
    pub wal_group_commit: GroupCommitConfig,
    /// Rotate the core WAL into segment files of about this size. With
    /// checkpoints, sealed segments a retained checkpoint covers move to
    /// `archive/` and leave the byte budget; without rotation nothing can be
    /// archived. None (default): one file.
    #[serde(default)]
    pub core_wal_segment_bytes: Option<u64>,
    /// Kernel state checkpoints of the core WAL (default on).
    #[serde(default)]
    pub core_wal_checkpoint: CheckpointConfig,
    /// Bounds on each WAL's archived segments; beyond them the oldest are
    /// deleted, and every deletion is logged. Default: keep everything.
    #[serde(default)]
    pub archive_retention: ArchiveLimit,
    /// Rotate the evidence WAL into segment files of about this size.
    #[serde(default)]
    pub evidence_wal_segment_bytes: Option<u64>,
    /// Sealed evidence segments kept in place besides segment 0 (the identity
    /// header) and the active one; older ones move to `archive/` and leave
    /// the evidence byte budget. Evidence is never replayed into the core, so
    /// a sealed segment is covered once it is durable. None (default): keep
    /// every segment in place.
    #[serde(default)]
    pub evidence_wal_retained_segments: Option<usize>,
    #[serde(default)]
    pub control_socket: Option<PathBuf>,
    /// Read-only reference instrument (Binance only), for example the
    /// traded asset's USDT perpetual: its public `bookTicker` stream is read
    /// on its own connection and enters the core as
    /// `Fact::ExternalQuote` at the local receive time, feeding the
    /// observation's `xdev` token only. Its loss or staleness makes `xdev`
    /// unknown and never touches the traded instrument's book. None
    /// (default): no reference stream.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_symbol: Option<String>,
    /// Public, read-only decision shadow: with a model release and public
    /// market data only (no private stream, no execution, no control
    /// socket, so no credentials are read and no write can be sent), the
    /// released policy's proposal at each of its reviews is computed on a
    /// copy of the artifact and written to the run log (`shadow_proposal`).
    /// The kernel never prepares a command from it. Default off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub decision_shadow: bool,
    /// Private read-only deployment: the private stream (and the offline
    /// `account-check` reads) of a real account, without any order
    /// capability: validation refuses it with `execution`, a control socket
    /// or the decision shadow, so no write can be built or sent. Default off.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read_only: bool,
    /// Startup account check (`account_check`) extras: the owner's record
    /// about the API key, logged beside the key item but never a basis for
    /// passing it (the item is read from apiRestrictions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_check: Option<AccountCheckConfig>,
    #[serde(default)]
    pub execution: Option<crate::driver::Config>,
    /// Discardable diagnostics log; never read back, never part of recovery.
    #[serde(default)]
    pub runlog: Option<crate::runlog::Config>,
    /// Local alert sink (`alerts::Config`): one JSON line per halt, fault,
    /// overload, WAL budget event, failed reconciliation or fatal stop, and
    /// an optional local command. None (default): off.
    #[serde(default)]
    pub alerts: Option<crate::alerts::Config>,
    pub binding: Binding,
    pub core: Config,
    pub core_wal: PathBuf,
    pub evidence_wal: PathBuf,
    pub stop_file: PathBuf,
    /// Ingress records the stream workers may queue ahead of the service.
    /// Sized for venue bursts (Kraken: 3 600+ book messages within a few
    /// hundred milliseconds); every slot is allocated up front.
    #[serde(default = "default_queue_capacity")]
    pub queue_capacity: usize,
    /// Ingress records the service applies per loop turn before it serves
    /// the model, the driver and the control socket again.
    #[serde(default = "default_batch_records")]
    pub maximum_batch_records: usize,
    pub maximum_record_bytes: usize,
    pub timeout_ms: u64,
    /// Consecutive unstable connections a stream worker tolerates before it
    /// gives up and the service stops. Planned rotations and overload
    /// resubscriptions do not count (`stream::run_with_clock`).
    pub reconnects: u32,
    /// A connection ready for at least this long clears that count.
    #[serde(default = "default_reconnect_reset_after_ms")]
    pub reconnect_reset_after_ms: u64,
    pub private: bool,
    /// Interval between client WebSocket pings; on a quiet market the pong is
    /// the only evidence that the connection is alive, so the feed health TTL
    /// (`core.safety_policy.health_ttl_ms`) must exceed it.
    #[serde(default = "default_ping_interval_ms")]
    pub ping_interval_ms: u64,
    /// A connection without any inbound frame for this long is dead.
    #[serde(default = "default_silence_timeout_ms")]
    pub silence_timeout_ms: u64,
    /// What a public ingress overload does (`OverloadConfig`).
    #[serde(default)]
    pub public_overload: OverloadConfig,
    /// When the monotonic clock is taken to have missed time (`ClockJumpConfig`).
    #[serde(default)]
    pub clock_jump: ClockJumpConfig,
    /// Optional local command run on each newly archived segment
    /// (`ArchiveCompression`). None (default): off.
    #[serde(default)]
    pub archive_compression: Option<ArchiveCompression>,
}
/// Offline compression of archived WAL segments by a local command, run as
/// argv (absolute program path first, no shell, only `PATH` in its
/// environment) with the archived segment's path appended, one segment at
/// a time on a worker thread, killed after `timeout_ms`. The command owns
/// the result: it may write `<segment>.<ext>` and remove the original.
/// Archive retention counts every `<segment>[.<suffix>]` file of a segment
/// together. A failure is logged and leaves the segment as it was; the
/// running service never reads archived segments.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArchiveCompression {
    pub command: Vec<String>,
    #[serde(default = "default_compression_timeout_ms")]
    pub timeout_ms: u64,
}
fn default_compression_timeout_ms() -> u64 {
    120_000
}
pub const MAXIMUM_COMPRESSION_TIMEOUT_MS: u64 = 600_000;
impl ArchiveCompression {
    fn validate(&self) -> Result<()> {
        let Some(program) = self.command.first() else {
            return Err("archive_compression.command needs a program".into());
        };
        if !Path::new(program).is_absolute() {
            return Err("archive_compression program must be an absolute path".into());
        }
        if self
            .command
            .iter()
            .any(|a| a.is_empty() || a.contains('\0'))
        {
            return Err("archive_compression arguments must be non-empty, without NUL".into());
        }
        if self.timeout_ms == 0 || self.timeout_ms > MAXIMUM_COMPRESSION_TIMEOUT_MS {
            return Err(format!(
                "archive_compression.timeout_ms must be within 1..={MAXIMUM_COMPRESSION_TIMEOUT_MS}"
            ));
        }
        Ok(())
    }
}
/// The worker running `ArchiveCompression` jobs.
struct Compressor {
    jobs: Option<mpsc::SyncSender<PathBuf>>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
    timeout: Duration,
}
impl Compressor {
    fn start(config: Option<&ArchiveCompression>, runlog: &crate::runlog::RunLog) -> Self {
        let Some(config) = config.cloned() else {
            return Self {
                jobs: None,
                stop: Arc::new(AtomicBool::new(true)),
                worker: None,
                timeout: Duration::ZERO,
            };
        };
        let (tx, rx) = mpsc::sync_channel::<PathBuf>(1024);
        let stop = Arc::new(AtomicBool::new(false));
        let timeout = Duration::from_millis(config.timeout_ms);
        let (flag, runlog) = (stop.clone(), runlog.clone());
        let worker = std::thread::spawn(move || {
            use crate::runlog::{Category, Event as Log, Reason};
            while let Ok(segment) = rx.recv() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                let mut argv = config.command.clone();
                argv.push(segment.to_string_lossy().into_owned());
                let started = Instant::now();
                let event = match crate::alerts::run_command(&argv, b"", timeout) {
                    Ok(()) => Log::new(Category::Wal, Reason::ArchiveCompressed)
                        .detail(&file_name(&segment)),
                    Err(reason) => Log::new(Category::Wal, Reason::ArchiveCompressFailed)
                        .detail(&format!("{}: {reason}", file_name(&segment))),
                };
                runlog.emit(event.value("elapsed_ms", started.elapsed().as_millis() as u64));
            }
        });
        Self {
            jobs: Some(tx),
            stop,
            worker: Some(worker),
            timeout,
        }
    }
    fn submit(&self, runlog: &crate::runlog::RunLog, segments: &[PathBuf]) {
        use crate::runlog::{Category, Event as Log, Reason};
        let Some(jobs) = &self.jobs else {
            return;
        };
        for segment in segments {
            if jobs.try_send(segment.clone()).is_err() {
                runlog.emit(
                    Log::new(Category::Wal, Reason::ArchiveCompressFailed)
                        .detail(&format!("{}: compression queue full", file_name(segment))),
                );
            }
        }
    }
    /// Lets the job in progress finish (bounded by its timeout), skips the
    /// rest: they stay uncompressed, as archived.
    fn finish(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        drop(self.jobs.take());
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + self.timeout + Duration::from_secs(1);
            while !worker.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if worker.is_finished() {
                let _ = worker.join();
            }
        }
    }
}
/// The service clock is monotonic and, on macOS and Linux, stops while the
/// host sleeps: a backlog read after waking would look fresh. Each loop turn
/// compares it with the wall clock. When their advances differ by more than
/// `maximum_skew_ms`, or one turn took longer than `maximum_loop_gap_ms`,
/// every feed is taken as stale: the queued public backlog is dropped, the
/// book is invalid and resubscribed from a snapshot, the private connection
/// is replaced and the account reconciled, and the venue deadman is taken
/// as possibly expired. Logged and alerted; not counted as an overload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ClockJumpConfig {
    pub maximum_skew_ms: u64,
    pub maximum_loop_gap_ms: u64,
}
impl Default for ClockJumpConfig {
    fn default() -> Self {
        Self {
            maximum_skew_ms: 2_000,
            maximum_loop_gap_ms: 10_000,
        }
    }
}
/// A monotonic/wall clock divergence between two loop turns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClockJump {
    pub mono_gap_ns: u64,
    pub wall_gap_ns: i64,
}
/// Compares successive (monotonic, wall) samples.
pub(crate) struct ClockWatch {
    last: Option<(u64, u64)>,
    skew_ns: u64,
    gap_ns: u64,
    /// A jump seen right before a tick, handled at the next turn's start.
    pending: Option<ClockJump>,
}
impl ClockWatch {
    pub(crate) fn new(config: ClockJumpConfig) -> Self {
        Self {
            last: None,
            skew_ns: config.maximum_skew_ms.saturating_mul(1_000_000),
            gap_ns: config.maximum_loop_gap_ms.saturating_mul(1_000_000),
            pending: None,
        }
    }
    /// At a turn's start: the jump to handle now, if any.
    pub(crate) fn turn(&mut self, mono_ns: u64, wall_ns: u64) -> Option<ClockJump> {
        self.pending
            .take()
            .or_else(|| self.sample(mono_ns, wall_ns))
    }
    /// Right before the model and driver tick: false when the host slept
    /// (or the process stalled) since the last sample. The tick must then
    /// not run on what was drained before the jump; `turn` returns it next.
    pub(crate) fn before_tick(&mut self, mono_ns: u64, wall_ns: u64) -> bool {
        match self.sample(mono_ns, wall_ns) {
            Some(jump) => {
                self.pending = Some(jump);
                false
            }
            None => true,
        }
    }
    /// The jump since the previous sample, if any. Wall time moving back
    /// counts as a divergence too.
    pub(crate) fn sample(&mut self, mono_ns: u64, wall_ns: u64) -> Option<ClockJump> {
        let previous = self.last.replace((mono_ns, wall_ns));
        let (mono, wall) = previous?;
        let mono_gap_ns = mono_ns.saturating_sub(mono);
        let wall_gap = i128::from(wall_ns) - i128::from(wall);
        let skew = (wall_gap - i128::from(mono_gap_ns)).unsigned_abs();
        (skew > u128::from(self.skew_ns) || mono_gap_ns > self.gap_ns).then(|| ClockJump {
            mono_gap_ns,
            wall_gap_ns: i64::try_from(wall_gap).unwrap_or(if wall_gap < 0 {
                i64::MIN
            } else {
                i64::MAX
            }),
        })
    }
}
/// Book invalidation reason after a clock jump.
pub const CLOCK_JUMP: &str = "clock_jump";
/// Wall clock in nanoseconds since the epoch (0 before it).
fn wall_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
}
/// A public connection whose records cannot be queued, or wait longer than
/// the backlog bound, is overloaded: its queued backlog is dropped, the book
/// is invalid (the gate admits no new risk on it and resting quotes are
/// withdrawn) and the worker subscribes afresh from a snapshot. More than
/// `maximum` overloads within `window_ms` stop the service fail-safe. Private
/// evidence cannot be shed: a private overload always stops the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct OverloadConfig {
    pub maximum: u32,
    pub window_ms: u64,
    /// Public records waiting longer than this are a backlog to shed. With
    /// execution the delivery deadline (`recovery.health_ttl_ms`) applies.
    pub maximum_backlog_ms: u64,
}
impl Default for OverloadConfig {
    fn default() -> Self {
        Self {
            maximum: 3,
            window_ms: 300_000,
            maximum_backlog_ms: 5_000,
        }
    }
}
/// Overload instants within the configured window.
pub(crate) struct OverloadWindow {
    maximum: u32,
    window: Duration,
    events: std::collections::VecDeque<Instant>,
}
impl OverloadWindow {
    pub(crate) fn new(maximum: u32, window: Duration) -> Self {
        Self {
            maximum,
            window,
            events: std::collections::VecDeque::new(),
        }
    }
    /// Records an overload at `now`; true when the window now holds more
    /// than `maximum` of them.
    pub(crate) fn exceeded(&mut self, now: Instant) -> bool {
        while self
            .events
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= self.window)
        {
            self.events.pop_front();
        }
        self.events.push_back(now);
        self.events.len() > self.maximum as usize
    }
}
/// Kernel checkpoints of the core WAL. A checkpoint is written after the
/// loop's commit once either interval has passed; resume starts from the
/// newest one that verifies and replays only the records after it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CheckpointConfig {
    pub enabled: bool,
    pub every_records: u64,
    pub every_bytes: u64,
    /// Checkpoints kept. Core segments are archived only once this many
    /// exist, and only those the oldest kept one covers, so every kept
    /// checkpoint can still be resumed from.
    pub retained: usize,
    /// Largest checkpoint file; a larger state is not checkpointed. The
    /// checkpoint files count against `maximum_core_wal_bytes`.
    pub maximum_bytes: u64,
}
impl Default for CheckpointConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            every_records: 200_000,
            every_bytes: 64 << 20,
            retained: 2,
            maximum_bytes: mm_core::engine::DEFAULT_CHECKPOINT_BYTES,
        }
    }
}
impl CheckpointConfig {
    fn policy(&self) -> Option<CheckpointPolicy> {
        self.enabled.then_some(CheckpointPolicy {
            every_records: self.every_records,
            every_bytes: self.every_bytes,
            retained: self.retained,
            maximum_bytes: self.maximum_bytes,
        })
    }
}
pub const PUBLIC_OVERLOAD_HALT: &str = "public_ingress_overload";
/// Book invalidation (and evidence fault) once the core WAL can no longer
/// record public observations: public observation stops for this run.
pub const PUBLIC_WAL_RESERVE: &str = "core_wal_reserve_reached";
fn default_wal_bytes() -> u64 {
    1 << 30
}
/// About 16x the largest burst measured on PF_XBTUSD (one turn drained 3 619
/// records). Memory: 65 536 preallocated slots of `INGRESS_SLOT_BYTES` (about
/// 9 MiB), plus each queued record's raw frame, about 25 MiB when full.
pub const DEFAULT_QUEUE_CAPACITY: usize = 65_536;
/// Upper bound of one preallocated ingress queue slot (pinned by a test).
pub const INGRESS_SLOT_BYTES: usize = 144;
fn default_queue_capacity() -> usize {
    DEFAULT_QUEUE_CAPACITY
}
fn default_batch_records() -> usize {
    4096
}
fn default_ping_interval_ms() -> u64 {
    ConfigFile::default_stream_tuning()
        .ping_interval
        .as_millis() as u64
}
fn default_reconnect_reset_after_ms() -> u64 {
    stream::DEFAULT_RECONNECT_RESET_AFTER.as_millis() as u64
}
fn default_silence_timeout_ms() -> u64 {
    ConfigFile::default_stream_tuning()
        .silence_timeout
        .as_millis() as u64
}
/// Longest normal interval between reference/mark pushes: Kraken `ticker`
/// and Binance `markPrice@1s` both publish about once a second.
const REFERENCE_PERIOD_MS: u64 = 1_000;
/// Feed TTL in reference periods, so one late or lost push is not an outage.
const REFERENCE_PERIODS_PER_TTL: u64 = 3;
/// With execution, the oldest index/reference and executable depth a released
/// model may decide on (`ModelRelease::maximum_market_age_ns`). Three
/// reference periods: one late ticker push is tolerated, a stalled market is
/// not. The feed TTL (`core.safety_policy.health_ttl_ms`) only proves the
/// connection alive and may be far longer.
pub const MAXIMUM_EXECUTION_MARKET_AGE_NS: u64 =
    REFERENCE_PERIOD_MS * REFERENCE_PERIODS_PER_TTL * 1_000_000;
/// With execution, the longest ingress delivery deadline and account health
/// lifetime (`execution.recovery.health_ttl_ms`).
pub const MAXIMUM_EXECUTION_DELIVERY_MS: u64 = 5_000;
/// Market freshness of a service that can hold orders: the delivery deadline
/// is bounded, and a released model's market age is bounded.
/// Deadman renewals, one per `renewal_interval_ms` whether confirmed or
/// lost, may take at most half of every budget dimension they are charged
/// to (`command_costs.deadman`): a window of `window_ms` holds up to
/// `window_ms / interval + 1` of them. The other half is left to orders,
/// cancels and reads.
pub fn deadman_request_load(core: &mm_core::engine::Config) -> Result<()> {
    core.safety_policy.validate()?;
    let interval = core.safety_policy.renewal_interval_ms();
    let costs = core
        .requests
        .command_costs
        .get(mm_core::service::Kind::Deadman.cost_key())
        .ok_or("missing deadman request costs")?;
    for (dimension, cost) in costs {
        let limit = core
            .requests
            .budget
            .limits
            .get(dimension)
            .ok_or("deadman cost charged to an unknown budget dimension")?;
        let renewals = (limit.window_ms / interval).saturating_add(1);
        if cost.saturating_mul(renewals) > limit.capacity / 2 {
            return Err(format!(
                "deadman renewals every {interval} ms cost up to {} of {dimension}'s {} per \
                 {} ms, more than half",
                cost.saturating_mul(renewals),
                limit.capacity,
                limit.window_ms
            ));
        }
    }
    Ok(())
}
pub fn validate_execution_freshness(
    execution: &crate::driver::Config,
    maximum_market_age_ns: Option<u64>,
) -> Result<()> {
    validate_execution_freshness_for(execution, maximum_market_age_ns, false)
}
/// `validate_execution_freshness`; `experiment`: the kernel's restricted
/// experiment quotes instead of a release (its book and health freshness
/// are the kernel's own gates), so no release market age is required.
pub fn validate_execution_freshness_for(
    execution: &crate::driver::Config,
    maximum_market_age_ns: Option<u64>,
    experiment: bool,
) -> Result<()> {
    let delivery = execution.recovery.health_ttl_ms;
    if delivery > MAXIMUM_EXECUTION_DELIVERY_MS {
        return Err(format!(
            "execution.recovery.health_ttl_ms ({delivery}) exceeds \
             {MAXIMUM_EXECUTION_DELIVERY_MS} ms: it bounds how late market and account \
             evidence may be applied"
        ));
    }
    match maximum_market_age_ns {
        None if !execution.emergency_only && !experiment => {
            Err("execution that may quote requires model_release.maximum_market_age_ns".into())
        }
        Some(age) if age == 0 || age > MAXIMUM_EXECUTION_MARKET_AGE_NS => Err(format!(
            "model_release.maximum_market_age_ns ({age}) must be positive and at most \
             {MAXIMUM_EXECUTION_MARKET_AGE_NS} with execution; health_ttl_ms is feed \
             liveness, not market freshness"
        )),
        _ => Ok(()),
    }
}
/// Timing of a service that can hold orders, checked before it starts: each
/// rule names the values that contradict each other.
///
/// - Every request completes within `maximum_admission_ms`, which therefore
///   covers the HTTP `timeout_ms`, and the fencing lease outlives three of
///   them (`driver::Driver::with_claim`).
/// - A deadman renewal is sent only if, admitted now, it completes before
///   every health deadline (`driver::deadman_write_fits`). Account health
///   lasts `recovery.health_ttl_ms` from a recovery commit; the transport
///   deadlines it carries run from the last heartbeat before that commit,
///   up to `ping_interval_ms` earlier on a quiet connection. The next
///   commit comes at most `refresh_ms` after the previous one, plus one
///   in-flight write that delays the next cycle's start
///   (`maximum_admission_ms`), plus the cycle itself (`maximum_cycle_ms`),
///   which must outlast one ping interval: its commit waits for a private
///   heartbeat after the account reads (`auto_recovery`).
///   So in steady state a renewal fits only if
///   `refresh_ms + maximum_cycle_ms + ping_interval_ms + 2 × maximum_admission_ms`
///   stays below `health_ttl_ms`. Otherwise renewals are skipped near the
///   end of every health period (`Driver::renewal_fits_health`).
/// - Without `recovery.light`, recovery cycles start at most once per
///   `refresh_ms`, each sending at least
///   `auto_recovery::minimum_queries_per_cycle` queries. With it, a light
///   refresh (`auto_recovery::LIGHT_QUERIES_PER_REFRESH` queries) starts at
///   most once per `refresh_ms`, a full cycle (without the commission read)
///   at most once per `full_spacing_ms` and the commission read at most
///   once per `commission_refresh_ms`. With the deadman renewals they may
///   take at most three quarters of every configured budget dimension they
///   are charged to, leaving the rest to orders and cancels; a cycle that
///   waits for budget runs past `maximum_cycle_ms` and is abandoned.
/// - The same load, at the venue's documented per-endpoint costs, fits in
///   three quarters of every venue rate-limit pool (`request_load::check`):
///   the configured budget charges every read the same `query` cost, the
///   venue does not.
pub fn validate_execution_timing(
    config: &ConfigFile,
    execution: &crate::driver::Config,
) -> Result<()> {
    let admission = execution.maximum_admission_ms;
    let timeout = config.timeout_ms;
    if admission < timeout {
        return Err(format!(
            "execution.maximum_admission_ms ({admission}) is below timeout_ms ({timeout}): a \
             request may still be in flight after its admission bound"
        ));
    }
    let lease = execution.lease_ms;
    if lease <= admission.saturating_mul(3) {
        return Err(format!(
            "execution.lease_ms ({lease}) must exceed 3 × execution.maximum_admission_ms \
             ({admission})"
        ));
    }
    let recovery = &execution.recovery;
    let ttl = recovery.health_ttl_ms;
    if admission >= ttl {
        return Err(format!(
            "execution.maximum_admission_ms ({admission}) is not below \
             execution.recovery.health_ttl_ms ({ttl}): no deadman renewal could complete \
             within account health"
        ));
    }
    let ping = config.ping_interval_ms;
    if ping >= ttl {
        return Err(format!(
            "ping_interval_ms ({ping}) is not below execution.recovery.health_ttl_ms ({ttl}): \
             on a quiet private connection the heartbeat is older than the transport health"
        ));
    }
    let cycle = recovery.maximum_cycle_ms;
    if cycle <= ping {
        return Err(format!(
            "execution.recovery.maximum_cycle_ms ({cycle}) is not above ping_interval_ms ({ping}): \
             a recovery commit waits for a private heartbeat after its account reads"
        ));
    }
    let needed = recovery
        .refresh_ms
        .saturating_add(recovery.maximum_cycle_ms)
        .saturating_add(ping)
        .saturating_add(admission.saturating_mul(2));
    if needed >= ttl {
        return Err(format!(
            "execution.recovery.health_ttl_ms ({ttl}) must exceed recovery.refresh_ms ({}) + \
             recovery.maximum_cycle_ms ({}) + ping_interval_ms ({ping}) + 2 × \
             execution.maximum_admission_ms ({admission}) = {needed}: otherwise health expires \
             before a deadman renewal admitted late in a refresh period completes",
            recovery.refresh_ms, recovery.maximum_cycle_ms
        ));
    }
    let core = &config.core;
    // Every stream request of an execution run is admitted through the
    // request budget (`stream::run_with_clock`, `broker::permit`): without
    // a cost, each connection fails at its first permit.
    use mm_core::service::Kind;
    let stream_kinds: &[Kind] = match config.binding.venue {
        crate::Venue::Binance => &[
            Kind::WsConnect,
            Kind::WsMessage,
            Kind::PublicRead,
            Kind::ListenKey,
        ],
        crate::Venue::Kraken => &[Kind::WsConnect, Kind::WsMessage],
    };
    for kind in stream_kinds {
        if !core.requests.command_costs.contains_key(kind.cost_key()) {
            return Err(format!(
                "missing {} request costs: every stream connection of an execution run is \
                 admitted through core.requests.command_costs",
                kind.cost_key()
            ));
        }
    }
    let interval = core.safety_policy.renewal_interval_ms();
    #[cfg(test)]
    let unchecked = execution.unchecked_venue_load;
    #[cfg(not(test))]
    let unchecked = false;
    if !unchecked {
        crate::request_load::check(&config.binding, recovery, interval)?;
    }
    // (what, queries each, period): the cycles that start at most once per
    // period.
    let binding = &config.binding;
    let full = crate::auto_recovery::full_queries_without_commission(binding);
    let commission = u64::from(crate::auto_recovery::reads_commission(binding));
    let cycles: Vec<(&str, u64, u64)> = match &recovery.light {
        None => vec![("recovery cycles", full + commission, recovery.refresh_ms)],
        Some(light) => vec![
            (
                "light refreshes",
                crate::auto_recovery::LIGHT_QUERIES_PER_REFRESH,
                recovery.refresh_ms,
            ),
            ("full cycles", full, light.full_spacing_ms),
            ("commission reads", commission, light.commission_refresh_ms),
        ],
    };
    let query_costs = core
        .requests
        .command_costs
        .get(mm_core::service::Kind::Query.cost_key())
        .ok_or("missing query request costs")?;
    let deadman_costs = core
        .requests
        .command_costs
        .get(mm_core::service::Kind::Deadman.cost_key())
        .ok_or("missing deadman request costs")?;
    for (dimension, limit) in &core.requests.budget.limits {
        let query = query_costs.get(dimension).copied().unwrap_or(0);
        let mut parts = Vec::new();
        let mut reads = 0u64;
        for (what, queries, period) in &cycles {
            let count = (limit.window_ms / period.max(&1)).saturating_add(1);
            let cost = query.saturating_mul(*queries).saturating_mul(count);
            reads = reads.saturating_add(cost);
            parts.push(format!(
                "{count} {what} of at least {queries} queries ({cost})"
            ));
        }
        let renewals = (limit.window_ms / interval.max(1)).saturating_add(1);
        let deadman = deadman_costs
            .get(dimension)
            .copied()
            .unwrap_or(0)
            .saturating_mul(renewals);
        let load = reads.saturating_add(deadman);
        if load > limit.capacity / 4 * 3 {
            return Err(format!(
                "execution.recovery.refresh_ms ({}) against budget {dimension} ({} per {} ms): \
                 {} and {renewals} deadman renewals ({deadman}) take {load}, more than three \
                 quarters",
                recovery.refresh_ms,
                limit.capacity,
                limit.window_ms,
                parts.join(", ")
            ));
        }
    }
    Ok(())
}
/// Kraken closes a connection that sends no ping for a minute.
const KRAKEN_MAXIMUM_PING_INTERVAL_MS: u64 = 60_000;
/// Pure public observations are fsynced in batches bounded by a record count
/// and an age. Every order, cancel or service request is still preceded by a
/// durable record whose fsync covers the evidence WAL and every earlier core
/// record (`Engine::deferrable`, `Journal::set_barrier`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct GroupCommitConfig {
    /// false: every record is fsynced on its own, as before.
    pub enabled: bool,
    pub maximum_records: usize,
    pub maximum_age_ms: u64,
}
impl Default for GroupCommitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            maximum_records: 1024,
            maximum_age_ms: 5,
        }
    }
}
impl GroupCommitConfig {
    fn bounds(&self) -> Option<GroupCommit> {
        self.enabled.then(|| GroupCommit {
            maximum_records: self.maximum_records,
            maximum_age: Duration::from_millis(self.maximum_age_ms),
            ..GroupCommit::default()
        })
    }
}
/// The evidence WAL, shared with the core journal's fsync barrier.
#[derive(Clone)]
struct EvidenceLog(Arc<Mutex<Journal>>);
impl EvidenceLog {
    fn with<R>(&self, f: impl FnOnce(&mut Journal) -> Result<R>) -> Result<R> {
        f(&mut *self
            .0
            .lock()
            .map_err(|_| "evidence journal lock poisoned")?)
    }
    fn append(&self, evidence: &Evidence) -> Result<u64> {
        self.with(|j| j.append(evidence))
    }
    /// A raw stream record. Public observations are group-committed; the
    /// parsed payload is dropped when the raw frame is kept, since it is
    /// `serde_json::from_str(raw)` by construction.
    fn input(&self, record: &Record, deferred: bool) -> Result<u64> {
        let compact = matches!(record.kind.as_str(), "public" | "private") && record.raw.is_some();
        let stored = Evidence::Input(Record {
            payload: if compact {
                serde_json::Value::Null
            } else {
                record.payload.clone()
            },
            ..record.clone()
        });
        self.with(|j| {
            if deferred {
                j.append_deferred(&stored, Class::Routine)
            } else {
                j.append(&stored)
            }
        })
    }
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
    /// Incomplete final records dropped on resume (core WAL, evidence WAL).
    pub repaired_tails: Vec<TornTail>,
    pub clean_shutdown: bool,
    pub records: u64,
    pub failures: u64,
    /// Public records dropped unjournaled: queued backlog of overloaded
    /// connections, and every public record once the core WAL reached its
    /// safety reserve.
    pub shed_records: u64,
    /// Clock jumps seen (`ClockJumpConfig`).
    pub clock_jumps: u64,
    pub core_sequence: u64,
    pub position: i64,
    pub halted: Vec<String>,
}
impl ConfigFile {
    /// (soft, reserved) distances below `maximum_core_wal_bytes`.
    pub fn core_wal_reserves(&self) -> (u64, u64) {
        let soft = self
            .core_wal_soft_bytes
            .unwrap_or(self.maximum_core_wal_bytes / 8);
        let reserved = self
            .core_wal_reserved_bytes
            .unwrap_or((self.maximum_core_wal_bytes / 16).min(soft));
        (soft, reserved)
    }
    pub fn default_stream_tuning() -> stream::Tuning {
        stream::Tuning::default()
    }
    /// The stream worker's liveness bounds from this configuration.
    pub fn stream_tuning(&self) -> stream::Tuning {
        stream::Tuning {
            ping_interval: Duration::from_millis(self.ping_interval_ms),
            silence_timeout: Duration::from_millis(self.silence_timeout_ms),
            reconnect_reset_after: Duration::from_millis(self.reconnect_reset_after_ms),
            ..Self::default_stream_tuning()
        }
    }
    /// Rules checked against the wall clock `now_ms` at start: the bound fee
    /// schedule is in effect (the fee gate decides on it, and the engine's
    /// logical clock cannot tell its expiry), and budget dimensions named
    /// after a Binance usage header have that header's window.
    fn validate_venue_rules(&self, now_ms: u128) -> Result<()> {
        if let Some(fees) = &self.binding.contract.fee_schedule
            && (u128::from(fees.effective_ms) > now_ms
                || fees.expires_ms.is_some_and(|e| u128::from(e) <= now_ms))
        {
            return Err("fee schedule not in effect now; refresh it before starting".into());
        }
        for (name, limit) in &self.core.requests.budget.limits {
            if name.starts_with("x-mbx-")
                && crate::rest::counter_window_ms(name) != Some(limit.window_ms)
            {
                return Err(format!(
                    "request budget dimension {name} must have its header's window"
                ));
            }
        }
        Ok(())
    }
    /// Feed health TTL against the longest normal gap between public frames.
    fn validate_liveness(&self) -> Result<()> {
        let ping = self.ping_interval_ms;
        let silence = self.silence_timeout_ms;
        let ttl = self.core.safety_policy.health_ttl_ms;
        if ping == 0 {
            return Err("ping_interval_ms must be positive".into());
        }
        if self.reconnect_reset_after_ms == 0 {
            return Err("reconnect_reset_after_ms must be positive".into());
        }
        if silence <= ping {
            return Err(format!(
                "silence_timeout_ms ({silence}) must exceed ping_interval_ms ({ping}): \
                 a pong must be able to arrive before the connection is declared dead"
            ));
        }
        if self.binding.venue == crate::Venue::Kraken && ping > KRAKEN_MAXIMUM_PING_INTERVAL_MS {
            return Err(format!(
                "ping_interval_ms ({ping}) exceeds the Kraken limit of \
                 {KRAKEN_MAXIMUM_PING_INTERVAL_MS} ms between pings"
            ));
        }
        if ttl <= ping {
            return Err(format!(
                "core.safety_policy.health_ttl_ms ({ttl}) must exceed ping_interval_ms \
                 ({ping}): on a quiet market the pong is the only proof the book is live"
            ));
        }
        let reference = REFERENCE_PERIOD_MS * REFERENCE_PERIODS_PER_TTL;
        if ttl < reference {
            return Err(format!(
                "core.safety_policy.health_ttl_ms ({ttl}) is below {REFERENCE_PERIODS_PER_TTL} \
                 reference/ticker periods ({reference} ms)"
            ));
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        self.binding.validate()?;
        self.validate_liveness()?;
        self.validate_venue_rules(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| "invalid UTC clock")?
                .as_millis(),
        )?;
        self.core.requests.budget.validate_throttle()?;
        if self
            .execution
            .as_ref()
            .is_some_and(|e| e.clock_check_interval_ms == 0)
        {
            return Err("execution.clock_check_interval_ms must be positive".into());
        }
        if self.public_overload.window_ms == 0 || self.public_overload.maximum_backlog_ms == 0 {
            return Err("public_overload window_ms and maximum_backlog_ms must be positive".into());
        }
        if self.clock_jump.maximum_skew_ms < 100
            || self.clock_jump.maximum_loop_gap_ms <= self.clock_jump.maximum_skew_ms
        {
            return Err(
                "clock_jump.maximum_skew_ms must be at least 100 and below maximum_loop_gap_ms"
                    .into(),
            );
        }
        let (soft, reserved) = self.core_wal_reserves();
        if reserved > soft || soft > self.maximum_core_wal_bytes {
            return Err("invalid core WAL reserves".into());
        }
        // The wal_budget halt latches one maximum record before the watermark;
        // without that room the service would start halted.
        if [self.core_wal_segment_bytes, self.evidence_wal_segment_bytes]
            .into_iter()
            .flatten()
            .any(|bytes| bytes <= 84)
        {
            return Err("WAL segment size below one record".into());
        }
        // A rotation adds one 48-byte segment header before the record.
        let rotation = if self.core_wal_segment_bytes.is_some() {
            48
        } else {
            0
        };
        if soft > 0
            && (self.maximum_record_bytes as u64).saturating_add(36 + rotation)
                > self.maximum_core_wal_bytes - soft
        {
            return Err("core WAL soft watermark leaves no room for one record".into());
        }
        if let Some(policy) = self.core_wal_checkpoint.policy() {
            policy.validate()?;
            // Steady state with archiving: segment 0, the segments since the
            // oldest kept checkpoint and the active one stay in place, with
            // the checkpoint files. They must fit below the soft watermark,
            // or the budget still halts.
            if let Some(segment) = self.core_wal_segment_bytes {
                let resident = (policy.retained as u64)
                    .saturating_mul(policy.every_bytes)
                    .saturating_add(segment.saturating_mul(3))
                    .saturating_add(policy.resident_bytes());
                if resident > self.maximum_core_wal_bytes - soft {
                    return Err(format!(
                        "core WAL checkpoints keep up to {resident} bytes in place, above the \
                         soft watermark of {} bytes",
                        self.maximum_core_wal_bytes - soft
                    ));
                }
            }
        }
        if let Some(reference) = &self.reference_symbol {
            crate::validate_symbol(reference)?;
            if self.binding.venue != crate::Venue::Binance
                || reference.eq_ignore_ascii_case(&self.binding.contract.identity.instrument)
            {
                return Err(
                    "reference_symbol is a Binance instrument other than the traded one".into(),
                );
            }
        }
        if self.read_only
            && (!self.private
                || self.execution.is_some()
                || self.control_socket.is_some()
                || self.decision_shadow)
        {
            return Err(
                "read_only is the private stream without order capability: private, no \
                 execution, no control socket, no decision shadow"
                    .into(),
            );
        }
        // The restricted experiment (`mm_core::experiment`) quotes by the
        // kernel's fixed rule instead of a model release: exactly one of
        // the two, and only in a service that executes (not a watchdog).
        if self.core.experiment.is_some() {
            if self.model_release.is_some()
                || self.model_release_file.is_some()
                || self.decision_shadow
            {
                return Err(
                    "core.experiment and model_release / model_release_file are exclusive: an \
                     experiment quotes by its own rule and installs no release"
                        .into(),
                );
            }
            if !self.private || self.execution.as_ref().is_none_or(|e| e.emergency_only) {
                return Err(
                    "core.experiment requires private evidence and an execution that is not \
                     emergency_only"
                        .into(),
                );
            }
        }
        if self.decision_shadow {
            if self.private || self.execution.is_some() || self.control_socket.is_some() {
                return Err(
                    "decision_shadow is public and read-only: no private stream, no execution \
                     and no control socket"
                        .into(),
                );
            }
            if self.model_release.is_none() && self.model_release_file.is_none() {
                return Err("decision_shadow requires a model release".into());
            }
        }
        // A service that can hold orders must be able to leave; refuse to
        // start rather than discover the missing capability in an emergency.
        if let Some(execution) = &self.execution {
            self.core.contract.validate_safe_exit()?;
            deadman_request_load(&self.core)?;
            if !self.private {
                return Err("execution requires private evidence".into());
            }
            validate_execution_freshness_for(
                execution,
                self.model_release
                    .as_ref()
                    .map(|release| release.maximum_market_age_ns),
                self.core.experiment.is_some(),
            )?;
            execution.recovery.validate()?;
            validate_execution_timing(self, execution)?;
        }
        if mm_core::joint::identity::fingerprint(&self.core.contract)?
            != mm_core::joint::identity::fingerprint(&self.binding.contract)?
            || self.queue_capacity == 0
            || self.maximum_batch_records == 0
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
        if let Some(compression) = &self.archive_compression {
            compression.validate()?;
        }
        if let Some(alerts) = &self.alerts {
            alerts.validate()?;
            if [&self.core_wal, &self.evidence_wal]
                .iter()
                .any(|wal| beside_wal(&alerts.file, wal))
                || [&self.core_wal, &self.evidence_wal, &self.stop_file]
                    .iter()
                    .any(|other| same_file(&alerts.file, other))
            {
                return Err(
                    "alert file must not be a WAL, a WAL segment, checkpoint or archive, \
                     or the stop file"
                        .into(),
                );
            }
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
/// `path` made absolute and lexically normalized: `.` dropped and `..`
/// resolved without consulting the file system.
fn lexical(path: &Path) -> PathBuf {
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}
/// Whether `file` names, lexically, `wal` itself or a file kept beside it
/// or in its `archive/` (segments, checkpoints, temporaries).
fn beside_wal(file: &Path, wal: &Path) -> bool {
    let (file, wal) = (lexical(file), lexical(wal));
    if file == wal {
        return true;
    }
    let (Some(directory), Some(name)) = (wal.parent(), wal.file_name()) else {
        return false;
    };
    let mut prefix = name.to_os_string();
    prefix.push(".");
    file.file_name()
        .is_some_and(|f| f.as_encoded_bytes().starts_with(prefix.as_encoded_bytes()))
        && file
            .parent()
            .is_some_and(|p| p == directory || p == directory.join("archive"))
}
/// Both paths exist and are the same file (symlinks followed, hard links
/// included).
fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => lexical(a) == lexical(b),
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
    // Before anything else: a SIGTERM or SIGINT from here on stops the
    // service the way the stop file does (`signals`).
    crate::signals::install()?;
    run_stoppable(
        config,
        resume,
        duration,
        claimed,
        Arc::new(crate::registry::default_registry()),
        None,
        &wall_ns,
        Some(crate::signals::requested()),
        VenueIo::production(),
    )
}
/// How the execution driver reaches the venue: its REST client, account
/// credentials and clock probe (`driver::Link`). Outside tests
/// `VenueIo::production` is the only constructor, and only the production
/// entry (`run_claimed`) and the test-only wrappers pass one: the
/// production client (`Client::new`: public DNS, webpki roots, no proxy),
/// `Credentials::from_env` and the system wall clock. Stream workers reach
/// the venue through the adapter registry (`stream::run`).
pub(crate) struct VenueIo {
    link: Box<LinkFactory>,
}
/// Builds the driver's link for a binding, REST timeout and body bound.
type LinkFactory = dyn Fn(&Binding, Duration, usize) -> Result<crate::driver::Link>;
impl VenueIo {
    pub(crate) fn production() -> Self {
        Self {
            link: Box::new(|binding, timeout, maximum_bytes| {
                Ok(crate::driver::Link {
                    client: crate::rest::Client::new(
                        binding.venue,
                        binding.environment,
                        timeout,
                        maximum_bytes,
                    )?,
                    credentials: crate::auth::Credentials::from_env(binding.venue)?,
                    probe: crate::driver::ClockProbe::system(),
                })
            }),
        }
    }
    /// A link built by the test (a loopback venue double, fake
    /// credentials, a scripted clock). Test builds only.
    #[cfg(test)]
    pub(crate) fn injected(
        link: impl Fn(&Binding, Duration, usize) -> Result<crate::driver::Link> + 'static,
    ) -> Self {
        Self {
            link: Box::new(link),
        }
    }
    fn link(
        &self,
        binding: &Binding,
        timeout: Duration,
        maximum_bytes: usize,
    ) -> Result<crate::driver::Link> {
        (self.link)(binding, timeout, maximum_bytes)
    }
}
/// Same service with an injected adapter registry (fixture streams in tests).
#[cfg(test)]
pub(crate) fn run_with(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
    registry: Arc<crate::registry::AdapterRegistry>,
) -> Result<Report> {
    run_with_exit(config, resume, duration, claimed, registry, None)
}
/// Best-effort emergency exit before a fatal stop (private ingress overload,
/// repeated public overload): the kernel's emergency plan for the latched
/// halt, sent through the driver's durable, budgeted send path. Whatever it
/// cannot send in time is left to the venue deadman.
pub(crate) trait StopExit {
    /// One bounded scheduler step that admits no new risk.
    fn step(&mut self, engine: &mut Engine, session: &mut Session) -> Result<()>;
    /// Nothing left to plan or send, and nothing in flight.
    fn settled(&self, engine: &Engine, now_ns: u64) -> Result<bool>;
}
impl StopExit for crate::driver::Driver {
    fn step(&mut self, engine: &mut Engine, session: &mut Session) -> Result<()> {
        self.tick_with_ingress(engine, session, false).map(|_| ())
    }
    fn settled(&self, engine: &Engine, now_ns: u64) -> Result<bool> {
        Ok(self.quiescent() && !exit_work_pending(engine.state(), now_ns)?)
    }
}
/// Whether the kernel's emergency exit still has a cancel or reduce to plan
/// or to send at `now_ns`.
pub fn exit_work_pending(state: &mm_core::engine::State, now_ns: u64) -> Result<bool> {
    if state
        .commands
        .keys()
        .any(|id| state.safety_sendable(*id, now_ns))
    {
        return Ok(true);
    }
    let next = state
        .commands
        .keys()
        .next_back()
        .copied()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or("command id overflow")?;
    Ok(state
        .exit_plan(now_ns, next)?
        .is_some_and(|(_, plan)| !plan.commands.is_empty()))
}
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StopExitOutcome {
    Settled { steps: u64 },
    TimedOut { steps: u64 },
    Failed { steps: u64, reason: String },
}
/// Runs `exit` until it settles, fails or `deadline` passes.
pub(crate) fn exit_before_stop(
    exit: &mut dyn StopExit,
    engine: &mut Engine,
    session: &mut Session,
    deadline: Instant,
    now_ns: impl Fn() -> Result<u64>,
) -> StopExitOutcome {
    let mut steps = 0u64;
    loop {
        let settled = now_ns().and_then(|now| exit.settled(engine, now));
        match settled {
            Ok(true) => return StopExitOutcome::Settled { steps },
            Ok(false) => {}
            Err(reason) => return StopExitOutcome::Failed { steps, reason },
        }
        if Instant::now() >= deadline {
            return StopExitOutcome::TimedOut { steps };
        }
        steps = steps.saturating_add(1);
        if let Err(reason) = exit.step(engine, session) {
            return StopExitOutcome::Failed { steps, reason };
        }
        // The send runs on its own worker; poll it without spinning.
        std::thread::sleep(Duration::from_millis(1));
    }
}
/// `run_with`, with a stand-in for the driver's fatal-stop exit (tests).
#[cfg(test)]
pub(crate) fn run_with_exit(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
    registry: Arc<crate::registry::AdapterRegistry>,
    injected_exit: Option<Box<dyn StopExit>>,
) -> Result<Report> {
    run_with_clock(
        config,
        resume,
        duration,
        claimed,
        registry,
        injected_exit,
        &wall_ns,
    )
}
/// `run_with_exit`, with an injected wall clock (tests).
#[cfg(test)]
pub(crate) fn run_with_clock(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
    registry: Arc<crate::registry::AdapterRegistry>,
    injected_exit: Option<Box<dyn StopExit>>,
    wall: &dyn Fn() -> u64,
) -> Result<Report> {
    run_stoppable(
        config,
        resume,
        duration,
        claimed,
        registry,
        injected_exit,
        wall,
        None,
        VenueIo::production(),
    )
}
/// `run_with_clock`, with a stop request besides the stop file and the
/// duration: the production entry passes the flag its SIGTERM/SIGINT
/// handler sets (`signals`); tests pass their own.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_stoppable(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
    registry: Arc<crate::registry::AdapterRegistry>,
    mut injected_exit: Option<Box<dyn StopExit>>,
    wall: &dyn Fn() -> u64,
    stop_requested: Option<&AtomicBool>,
    io: VenueIo,
) -> Result<Report> {
    use crate::runlog::{Category, Event as Log, Reason, Stage};
    config.validate()?;
    // Before WALs are created and before any worker can resolve or connect.
    crate::network::arm(&state_dir(&config))?;
    if config.stop_file.exists() {
        return Err("remove existing stop file before starting service".into());
    }
    let (alerts, alerts_guard) = match &config.alerts {
        Some(sink) => {
            let (alerts, guard) = crate::alerts::start(
                sink,
                config.binding.venue.name(),
                &config.binding.contract.identity.instrument,
            )?;
            (alerts, Some(guard))
        }
        None => (crate::alerts::Alerts::disabled(), None),
    };
    let mut alert_watch = crate::alerts::Watch::default();
    let mut repaired_tails = Vec::new();
    let mut resumed_from = None;
    // The core WAL and its checkpoints name an installed release by hash
    // only (`Event::InstallRelease`): its artifact, loaded from the release
    // file (sha256 checked by `load`), is registered before the WAL is
    // resumed. A WAL installed from another release does not resume.
    if let Some(release) = &config.model_release {
        mm_core::joint::qvi_runtime::register_release_artifact(release.artifact.clone())?;
    }
    let mut engine = if resume {
        let resumed = Engine::resume_report(
            &config.core_wal,
            config.maximum_record_bytes,
            config.wal_tail_policy,
        )?;
        repaired_tails.extend(resumed.repaired);
        resumed_from = Some(resumed.origin);
        resumed.engine
    } else {
        Engine::create(
            &config.core_wal,
            config.core.clone(),
            config.maximum_record_bytes,
        )?
    };
    engine.set_journal_segment_bytes(config.core_wal_segment_bytes)?;
    engine.set_checkpoint_policy(config.core_wal_checkpoint.policy())?;
    engine.set_journal_maximum_bytes(config.maximum_core_wal_bytes)?;
    let (soft, reserved) = config.core_wal_reserves();
    engine.set_journal_reserves(soft, reserved)?;
    config.binding.bind_engine(&mut engine)?;
    let hash = mm_core::joint::identity::fingerprint(&config.binding)?;
    // The final evidence record of the previous run: its stop record, when
    // it got as far as writing one.
    let mut last_stop: Option<(u64, bool)> = None;
    let mut journal = if resume {
        let mut first = true;
        let (journal, repaired) = Journal::resume_with_policy(
            &config.evidence_wal,
            config.maximum_record_bytes,
            config.wal_tail_policy,
            |row| {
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
                last_stop = row
                    .payload
                    .get("Stopped")
                    .and_then(|s| s.get("clean"))
                    .and_then(serde_json::Value::as_bool)
                    .map(|clean| (row.sequence, clean));
                Ok(())
            },
        )?;
        if first {
            return Err("empty evidence journal".into());
        }
        repaired_tails.extend(repaired);
        journal
    } else {
        let mut j = Journal::create(&config.evidence_wal, config.maximum_record_bytes)?;
        j.append(&Evidence::Initialize { binding_hash: hash })?;
        j
    };
    journal.set_maximum_bytes(config.maximum_evidence_wal_bytes)?;
    // Evidence records are logged before the core applies them, so none can be
    // refused early. Its watermark only halts the core while room remains.
    journal.set_reserves(config.maximum_evidence_wal_bytes / 8, 0)?;
    journal.set_segment_bytes(config.evidence_wal_segment_bytes)?;
    let group = config.wal_group_commit.bounds();
    if let Some(bounds) = group {
        journal.set_group_commit(bounds)?;
    }
    let journal = EvidenceLog(Arc::new(Mutex::new(journal)));
    bind_evidence(&mut engine, &journal, group)?;
    // The run report is only written at exit; a repair must be visible now.
    for tail in &repaired_tails {
        eprintln!(
            "wal torn tail repaired: {}",
            serde_json::to_string(tail).map_err(|e| e.to_string())?
        );
    }
    // New connections always require new snapshots. An existing trading account
    // remains reconciliation-locked until historical evidence is restored.
    let mut session = Session::new(config.binding.clone(), &engine, SupportDomain::default())?;
    if let Some(release) = config.model_release.clone() {
        session.configure_model(&mut engine, release)?;
        if config.decision_shadow {
            session.enable_decision_shadow(&engine)?;
        }
    }
    let origin = Instant::now();
    let base_ns = engine
        .state()
        .clock_ns
        .checked_add(1)
        .ok_or("clock overflow")?;
    if config.execution.as_ref().is_some_and(|e| {
        !config.private
            || (!e.emergency_only
                && config.model_release.is_none()
                && config.core.experiment.is_none())
    }) {
        return Err(
            "execution requires private evidence and a fixed model release or a core.experiment"
                .into(),
        );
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
    if resume {
        resume_after_stop(
            &config,
            last_stop,
            &mut engine,
            &mut session,
            &runlog,
            &alerts,
            &mut alert_watch,
        )?;
    }
    let mut watch = crate::runlog::Watch::default();
    let mut connections = crate::runlog::Connections::default();
    let mut latency = crate::runlog::Latency::new(
        config
            .runlog
            .as_ref()
            .map_or(u64::MAX, |r| r.latency_window_ms),
    );
    watch.observe(&runlog, engine.state(), base_ns);
    alert_watch.observe(&alerts, engine.state());
    if let Some(origin) = &resumed_from {
        for reason in &origin.rejected {
            runlog.emit(Log::new(Category::Wal, Reason::CheckpointRejected).detail(reason));
            eprintln!("core checkpoint rejected: {reason}");
        }
        for path in &origin.quarantined {
            runlog.emit(
                Log::new(Category::Wal, Reason::CheckpointQuarantined)
                    .detail(&path.file_name().unwrap_or_default().to_string_lossy()),
            );
        }
        log_removed_temporaries(&runlog, &origin.removed_temporaries);
        let mut event = Log::new(Category::Wal, Reason::ResumeCheckpoint)
            .wal_seq(engine.state().sequence)
            .value("replayed", origin.replayed)
            .value("rejected", origin.rejected.len() as u64);
        if let Some(checkpoint) = origin.checkpoint {
            event = event.value("checkpoint", checkpoint);
        }
        runlog.emit(event);
    }
    // Deletions beyond the archive bounds, each one logged.
    let compressor = Compressor::start(config.archive_compression.as_ref(), &runlog);
    // Deletions beyond the archive bounds, each one logged. The core's go
    // through the engine, which keeps its archive while fewer than the
    // retained checkpoints covering it are valid on disk.
    let retire = |runlog: &crate::runlog::RunLog, wal: &Path, core: Option<&Engine>| match core
        .map_or_else(
            || mm_core::journal::prune_archive(wal, config.archive_retention).map(Ok),
            |engine| engine.prune_archive(config.archive_retention),
        ) {
        Ok(Err(withheld)) => runlog.emit(
            Log::new(Category::Wal, Reason::ArchivePruneWithheld)
                .detail(&format!("{}: {withheld}", file_name(wal))),
        ),
        Ok(Ok(pruned)) => {
            for segment in pruned {
                runlog.emit(
                    Log::new(Category::Wal, Reason::ArchivePruned)
                        .detail(&wal.file_name().unwrap_or_default().to_string_lossy())
                        .value("segment", segment.index)
                        .value("bytes", segment.bytes),
                );
            }
        }
        // History only: the chain and the budget do not depend on it.
        Err(reason) => {
            runlog.emit(Log::new(Category::Wal, Reason::ArchivePruneFailed).detail(&reason))
        }
    };
    let control = config
        .control_socket
        .as_ref()
        .map(|p| crate::control::Server::bind(p, config.maximum_record_bytes))
        .transpose()?;
    // Nothing may reach the venue during a persisted rate-limit cooldown,
    // and the driver's startup requests are outside the request budget.
    if let Some(execution) = &config.execution {
        crate::driver::refuse_while_cooling_down(
            engine.state().requests.budget.blocked_until_ms,
            wall() / 1_000_000,
            execution.server_uncertainty_ms,
        )?;
    }
    // A stop requested during startup (SIGTERM/SIGINT through
    // `stop_requested`) is taken at every remaining startup step, not only
    // once the service loop runs: from the first step that sees it no venue
    // link is built, no startup request sent and no stream connected, and
    // the loop goes straight to the controlled stop (`shutdown_requested`,
    // `Stopped`). WAL replay above is not interrupted; the flag is read
    // right after it.
    let startup_stop = || stop_requested.is_some_and(|s| s.load(Ordering::SeqCst));
    let mut startup_interrupted = startup_stop();
    let mut experiment_log = config
        .core
        .experiment
        .is_some()
        .then(crate::experiment_log::ExperimentLog::default);
    let mut driver = config
        .execution
        .clone()
        .filter(|_| !startup_interrupted)
        .map(|c| {
            let link = io.link(
                &config.binding,
                Duration::from_millis(config.timeout_ms),
                config.maximum_record_bytes,
            )?;
            crate::driver::Driver::with_claim(
                c,
                &config.binding,
                origin,
                base_ns,
                config.timeout_ms,
                config.maximum_record_bytes,
                config.core.safety_policy.delivery_budget_ms,
                claimed,
                link,
            )
        })
        .transpose()?;
    if let Some(driver) = &mut driver {
        driver.set_runlog(runlog.clone());
    }
    // The driver's startup request (the Binance clock measurement) is
    // bounded by one request timeout; a stop that arrived meanwhile is
    // taken before any stream connects.
    startup_interrupted |= startup_stop();
    let gate = Arc::new(AtomicBool::new(config.execution.is_none()));
    let (budget_tx, budget_rx) = mpsc::sync_channel(config.maximum_batch_records);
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
    let restart_public = stream::Restart::default();
    let restart_private = stream::Restart::default();
    // Connections whose records could not be queued (or, public, waited past
    // the backlog bound): set by the workers and the service.
    let overload_public = stream::Restart::default();
    let overload_private = stream::Restart::default();
    // The reference stream's own restart flags: never requested by the
    // service (a stale or lost reference only makes `xdev` unknown).
    let restart_reference = stream::Restart::default();
    let overload_reference = stream::Restart::default();
    for (private, reference) in [(false, false), (true, false), (false, true)] {
        startup_interrupted |= startup_stop();
        if (private && !config.private)
            || (reference && config.reference_symbol.is_none())
            || startup_interrupted
        {
            continue;
        }
        let tx = tx.clone();
        let registry = registry.clone();
        let options = stream::Options {
            broker: broker.clone(),
            gate: Some(gate.clone()),
            venue: config.binding.venue,
            environment: config.binding.environment,
            symbol: if reference {
                config.reference_symbol.clone().unwrap_or_default()
            } else {
                config.binding.contract.identity.instrument.clone()
            },
            timeout_ms: config.timeout_ms,
            maximum_bytes: config.maximum_record_bytes,
            duration,
            reconnects: config.reconnects,
            private,
            reference,
            origin,
            base_ns,
            restart: if private {
                restart_private.clone()
            } else if reference {
                restart_reference.clone()
            } else {
                restart_public.clone()
            },
            overload: if private {
                overload_private.clone()
            } else if reference {
                overload_reference.clone()
            } else {
                overload_public.clone()
            },
            stop: stop.clone(),
            tuning: config.stream_tuning(),
        };
        let overload = options.overload.clone();
        let (options_venue, options_environment, reference_symbol) =
            (options.venue, options.environment, options.symbol.clone());
        workers.push(std::thread::spawn(move || {
            let result = registry
                .get(options.venue.name())
                .ok_or("venue adapter not registered".into())
                .and_then(|adapter| {
                    adapter.run_stream(options, &mut |mut r| {
                        // The service reads public and private frames from
                        // `raw` and journals them without the parsed copy:
                        // drop it here, off the service thread, so a queued
                        // record holds only its raw frame.
                        if matches!(r.kind.as_str(), "public" | "private" | "reference")
                            && r.raw.is_some()
                        {
                            r.payload = serde_json::Value::Null;
                        }
                        let connection = r.connection;
                        let disconnect = r.kind.ends_with("disconnect");
                        match tx.try_send(Ok(r)) {
                            Ok(()) => Ok(()),
                            Err(mpsc::TrySendError::Full(_)) => {
                                // The service learns of the lost records from
                                // this flag, ahead of the queued backlog.
                                if reference {
                                    // A dropped quote is replaced by the next.
                                    return Ok(());
                                }
                                overload.request(connection);
                                if private {
                                    Err("private evidence queue full; service stops".into())
                                } else if disconnect {
                                    // Stood in for by the overload flag.
                                    Ok(())
                                } else {
                                    Err("public ingress overload; fresh subscription required"
                                        .into())
                                }
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                Err("evidence consumer closed".into())
                            }
                        }
                    })
                });
            if let Err(reason) = result {
                if reference {
                    // The reference worker gave up: its quote is unknown for
                    // the rest of the run; the service goes on.
                    let _ = tx.send(Ok(stream::Record {
                        venue: options_venue,
                        environment: options_environment,
                        symbol: reference_symbol,
                        connection: u32::MAX,
                        receive_ns: 0,
                        kind: "reference_disconnect".into(),
                        payload: serde_json::json!({"reason": reason}),
                        raw: None,
                    }));
                } else {
                    let _ = tx.send(Err((private, reason)));
                }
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
    // Latest public connection whose backlog is being dropped.
    let mut shed_public: Option<u32> = None;
    let mut dropped = 0u64;
    // Records dropped from overloaded backlogs, and the overload event whose
    // backlog is still being dropped: (connection, total before it). Logged
    // once its backlog is gone, so it carries what that overload dropped.
    let mut overload_dropped = 0u64;
    let mut overload_pending: Option<(u32, u64)> = None;
    let note_overload =
        |runlog: &crate::runlog::RunLog, pending: &mut Option<(u32, u64)>, total: u64| {
            if let Some((connection, before)) = pending.take() {
                runlog.emit(
                    Log::new(Category::Connection, Reason::ReconnectIngressOverload)
                        .stream(false)
                        .epoch(connection.into())
                        .value("dropped", total.saturating_sub(before))
                        .value("dropped_total", total),
                );
            }
        };
    // Set once the core WAL reached its safety reserve (PUBLIC_WAL_RESERVE).
    let mut public_stopped = false;
    let mut clock = ClockWatch::new(config.clock_jump);
    let mut clock_jumps = 0u64;
    // Latest connections a record came from.
    let mut public_connection: Option<u32> = None;
    let mut private_connection: Option<u32> = None;
    let mut overloads = OverloadWindow::new(
        config.public_overload.maximum,
        Duration::from_millis(config.public_overload.window_ms),
    );
    let backlog_ns = config
        .execution
        .as_ref()
        .map_or(config.public_overload.maximum_backlog_ms, |e| {
            e.recovery.health_ttl_ms
        })
        .checked_mul(1_000_000)
        .ok_or("backlog bound overflow")?;
    // A fatal stop first sends what the kernel's emergency plan allows,
    // within one request timeout, then stops; the deadman covers the rest.
    let exit_timeout = Duration::from_millis(config.timeout_ms);
    let stop_exit = |engine: &mut Engine,
                     session: &mut Session,
                     driver: &mut Option<crate::driver::Driver>,
                     injected: &mut Option<Box<dyn StopExit>>| {
        let exit: &mut dyn StopExit = match (driver.as_mut(), injected.as_deref_mut()) {
            (Some(driver), _) => driver,
            (None, Some(exit)) => exit,
            (None, None) => return,
        };
        let deadline = Instant::now() + exit_timeout;
        let clock = || {
            base_ns
                .checked_add(
                    u64::try_from(origin.elapsed().as_nanos())
                        .map_err(|_| "stop exit clock overflow")?,
                )
                .ok_or_else(|| "stop exit clock overflow".to_string())
        };
        let outcome = exit_before_stop(exit, engine, session, deadline, clock);
        let event = match &outcome {
            StopExitOutcome::Settled { steps } => {
                Log::new(Category::Emergency, Reason::StopExitSettled).value("steps", *steps)
            }
            StopExitOutcome::TimedOut { steps } => {
                Log::new(Category::Emergency, Reason::StopExitTimedOut).value("steps", *steps)
            }
            StopExitOutcome::Failed { steps, reason } => {
                Log::new(Category::Emergency, Reason::StopExitFailed)
                    .value("steps", *steps)
                    .detail(reason)
            }
        };
        runlog.emit(event.wal_seq(engine.state().sequence));
        if !matches!(outcome, StopExitOutcome::Settled { .. }) {
            alerts.emit(
                crate::alerts::Kind::StopExit,
                &format!("{outcome:?}; venue deadman remains"),
                Some(engine.state().sequence),
            );
            eprintln!("emergency exit before stop incomplete: {outcome:?}; venue deadman remains");
        }
    };
    let result = (|| -> Result<()> {
        loop {
            // Sticky: no cancel/flatten is attempted because every request
            // would be refused locally. Resting orders fall to the venue
            // dead-man timer; the notice records the residual exposure.
            if let Some(notice) = crate::network::halt_notice() {
                engine.apply(Event::Trip {
                    reason: "compliance_halt".into(),
                })?;
                append_fault(
                    &journal,
                    &alerts,
                    Evidence::Fault {
                        private: config.private,
                        reason: notice,
                    },
                )?;
                failures += 1;
                return Err(
                    "compliance halt; service stopped and restart is refused until the halt file is cleared"
                        .into(),
                );
            }
            if shutdown_deadline.is_none()
                && (startup_interrupted
                    || config.stop_file.exists()
                    || stop_requested.is_some_and(|s| s.load(Ordering::SeqCst))
                    || duration.is_some_and(|d| origin.elapsed() >= d))
            {
                shutdown_started_ns = Some(
                    base_ns
                        .checked_add(
                            u64::try_from(origin.elapsed().as_nanos())
                                .map_err(|_| "shutdown clock overflow")?,
                        )
                        .ok_or("shutdown clock overflow")?,
                );
                begin_stop(&mut engine, &mut session, driver.as_mut())?;
                // Stopped during startup: nothing was connected or sent, so
                // there is no exit to wait for; the stop is judged at once
                // (unclean while an account was never reconciled).
                let wait = if startup_interrupted {
                    eprintln!("stop requested during startup; no connection was opened");
                    Duration::ZERO
                } else {
                    Duration::from_millis(
                        config
                            .execution
                            .as_ref()
                            .map_or(config.timeout_ms, |e| e.recovery.maximum_cycle_ms),
                    )
                };
                shutdown_deadline = Some(
                    Instant::now()
                        .checked_add(wait)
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
            let mono =
                u64::try_from(origin.elapsed().as_nanos()).map_err(|_| "service clock overflow")?;
            if let Some(jump) = clock.turn(mono, wall()) {
                clock_jumps = clock_jumps.saturating_add(1);
                commit(&journal, &mut engine)?;
                let detail = format!(
                    "monotonic clock advanced {} ms while the wall clock advanced {} ms",
                    jump.mono_gap_ns / 1_000_000,
                    jump.wall_gap_ns / 1_000_000
                );
                runlog.emit(
                    Log::new(Category::Process, Reason::ClockJump)
                        .wal_seq(engine.state().sequence)
                        .value("mono_gap_ms", jump.mono_gap_ns / 1_000_000)
                        .value("wall_gap_ms", jump.wall_gap_ns / 1_000_000)
                        .detail(&detail),
                );
                alerts.emit(
                    crate::alerts::Kind::ClockJump,
                    &detail,
                    Some(engine.state().sequence),
                );
                journal.append(&Evidence::Fault {
                    private: false,
                    reason: format!("{CLOCK_JUMP}: {detail}"),
                })?;
                // Everything queued was read before the jump was seen: the
                // public backlog is dropped (as shed records, not as an
                // overload), the book resubscribed from a snapshot.
                if let Some(connection) = public_connection {
                    shed_public = Some(shed_public.map_or(connection, |s| s.max(connection)));
                    restart_public.request(connection);
                }
                session.disconnect_public(&mut engine, CLOCK_JUMP)?;
                engine.apply(Event::ClockDiscontinuity {
                    mono_gap_ns: jump.mono_gap_ns,
                    wall_gap_ns: jump.wall_gap_ns,
                })?;
                // Private evidence is never shed; the connection is replaced
                // and the account reconciled before anything is sent again.
                if config.private {
                    session.disconnect(&mut engine, true)?;
                    if let Some(connection) = private_connection {
                        restart_private.request(connection);
                    }
                }
                if let Some(driver) = &mut driver {
                    driver.reset_recovery(&mut engine)?;
                }
                commit(&journal, &mut engine)?;
            }
            for _ in 0..config.maximum_batch_records {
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
            // bounded by maximum_batch_records so a continuously full queue cannot starve
            // the safety/lease driver tick: the driver runs every loop iteration,
            // not only when the ingress queue is empty.
            let mut drained = 0usize;
            // One batch, one fsync: while it is drained the group-commit age
            // bound is held in both journals, so its records (evidence,
            // frames, derived health, posterior updates) wait for the
            // closing commit below. Record and byte bounds still apply, and
            // any durable record (a private input, a halt) still commits all
            // before it; no write is sent from inside the batch.
            engine.hold_group_age(true);
            journal.with(|j| {
                j.hold_age(true);
                Ok(())
            })?;
            // A due checkpoint ends the batch early, so checkpoints follow
            // the record count however the ingress is batched.
            let mut checkpoint_cut = false;
            while drained < config.maximum_batch_records {
                if engine.checkpoint_due() {
                    checkpoint_cut = true;
                    break;
                }
                // Overloads first: they decide what the next record is worth.
                if overload_private.latest().is_some() {
                    commit(&journal, &mut engine)?;
                    runlog.emit(
                        Log::new(Category::Connection, Reason::PrivateIngressOverload).stream(true),
                    );
                    session.disconnect(&mut engine, true)?;
                    append_fault(
                        &journal,
                        &alerts,
                        Evidence::Fault {
                            private: true,
                            reason: "private ingress overload: evidence lost".into(),
                        },
                    )?;
                    failures += 1;
                    commit(&journal, &mut engine)?;
                    stop_exit(&mut engine, &mut session, &mut driver, &mut injected_exit);
                    return Err(
                        "private evidence queue overloaded; private evidence cannot be shed, \
                         service stopped and recovery-locked"
                            .into(),
                    );
                }
                if let Some(connection) = overload_public.latest()
                    && shed_public.is_none_or(|shed| connection > shed)
                {
                    shed_public = Some(connection);
                    note_overload(&runlog, &mut overload_pending, overload_dropped);
                    overload_pending = Some((connection, overload_dropped));
                    session.disconnect_public(&mut engine, PUBLIC_OVERLOAD_HALT)?;
                    if let Some(driver) = &mut driver {
                        driver.reset_recovery(&mut engine)?;
                    }
                    restart_public.request(connection);
                    append_fault(
                        &journal,
                        &alerts,
                        Evidence::Fault {
                            private: false,
                            reason: format!(
                                "public ingress overload: backlog of connection {connection} dropped"
                            ),
                        },
                    )?;
                    failures += 1;
                    if overloads.exceeded(Instant::now()) {
                        engine.apply(Event::Trip {
                            reason: PUBLIC_OVERLOAD_HALT.into(),
                        })?;
                        commit(&journal, &mut engine)?;
                        note_overload(&runlog, &mut overload_pending, overload_dropped);
                        stop_exit(&mut engine, &mut session, &mut driver, &mut injected_exit);
                        return Err(format!(
                            "public ingress overloaded more than {} times within {} ms; \
                             service stopped",
                            config.public_overload.maximum, config.public_overload.window_ms
                        ));
                    }
                }
                let received = match buffered.take().map_or_else(|| rx.try_recv(), Ok) {
                    Ok(record) => record,
                    Err(mpsc::TryRecvError::Empty | mpsc::TryRecvError::Disconnected) => {
                        // Nothing of the shed backlog is left queued.
                        note_overload(&runlog, &mut overload_pending, overload_dropped);
                        break;
                    }
                };
                drained = drained.checked_add(1).ok_or("drain count overflow")?;
                if let Ok(record) = &received
                    && !record.kind.starts_with("reference")
                {
                    let latest = if record.kind.starts_with("private") {
                        &mut private_connection
                    } else {
                        &mut public_connection
                    };
                    *latest = Some(latest.map_or(record.connection, |c| c.max(record.connection)));
                }
                // The shed connection's queued records are dropped unjournaled:
                // they never entered the service. Private records are kept.
                if let Ok(record) = &received
                    && is_public_record(&record.kind)
                    && shed_public.is_some_and(|shed| record.connection <= shed)
                {
                    dropped = dropped.saturating_add(1);
                    overload_dropped = overload_dropped.saturating_add(1);
                    continue;
                }
                // A successor's record: the shed backlog is behind it.
                if let Ok(record) = &received
                    && is_public_record(&record.kind)
                {
                    note_overload(&runlog, &mut overload_pending, overload_dropped);
                }
                // A core WAL at its safety reserve can no longer record public
                // observations: stop them for this run, before one is refused.
                // Resubscribing cannot help, and journaling unusable records
                // would spend the evidence budget private records need.
                if let Ok(record) = &received
                    && !record.kind.starts_with("private")
                    && (public_stopped || engine.routine_headroom_exhausted())
                {
                    if !public_stopped {
                        public_stopped = true;
                        commit(&journal, &mut engine)?;
                        session.disconnect_public(&mut engine, PUBLIC_WAL_RESERVE)?;
                        append_fault(
                            &journal,
                            &alerts,
                            Evidence::Fault {
                                private: false,
                                reason: format!(
                                    "{PUBLIC_WAL_RESERVE}: public observation stopped for this run"
                                ),
                            },
                        )?;
                        runlog.emit(
                            Log::new(Category::Connection, Reason::PublicStoppedWalReserve)
                                .stream(false)
                                .epoch(record.connection.into())
                                .wal_seq(engine.state().sequence),
                        );
                    }
                    dropped = dropped.saturating_add(1);
                    continue;
                }
                match received {
                    Ok(record) => {
                        let symbol = if record.kind.starts_with("reference") {
                            config.reference_symbol.as_deref().unwrap_or_default()
                        } else {
                            config.binding.contract.identity.instrument.as_str()
                        };
                        if record.venue != config.binding.venue
                            || record.environment != config.binding.environment
                            || record.symbol != symbol
                        {
                            return Err("foreign stream record identity".into());
                        }
                        let appended = Instant::now();
                        // Only public observations wait for the group commit;
                        // private and control records stay durable at once.
                        journal.input(
                            &record,
                            group.is_some()
                                && matches!(record.kind.as_str(), "public" | "reference"),
                        )?;
                        latency.record_since(Stage::EvidenceAppend, appended);
                        connections.record(&runlog, &record);
                        if journal.with(|j| Ok(j.past_soft_watermark()))?
                            && !engine.state().halted.contains(WAL_BUDGET_HALT)
                        {
                            engine.apply(Event::Trip {
                                reason: WAL_BUDGET_HALT.into(),
                            })?;
                        }
                        records = records.checked_add(1).ok_or("record count overflow")?;
                        let now = base_ns
                            .checked_add(
                                u64::try_from(origin.elapsed().as_nanos())
                                    .map_err(|_| "service clock overflow")?,
                            )
                            .ok_or("service clock overflow")?;
                        latency.record(Stage::IngressLag, now.saturating_sub(record.receive_ns));
                        // A public backlog past the bound is an overload: shed
                        // on the next record, as a full queue would be.
                        // A late reference quote is useless, not an overload:
                        // dropped (the next one replaces it).
                        if record.kind == "reference"
                            && now.saturating_sub(record.receive_ns) > backlog_ns
                        {
                            dropped = dropped.saturating_add(1);
                            continue;
                        }
                        if is_public_record(&record.kind)
                            && now.saturating_sub(record.receive_ns) > backlog_ns
                        {
                            overload_public.request(record.connection);
                            runlog.emit(
                                Log::new(Category::Connection, Reason::ReconnectDeliveryDeadline)
                                    .stream(false)
                                    .epoch(record.connection.into())
                                    .value("lag_ns", now.saturating_sub(record.receive_ns)),
                            );
                            continue;
                        }
                        if let Some(execution) = &config.execution
                            && record.kind.starts_with("private")
                            && now.saturating_sub(record.receive_ns)
                                > execution
                                    .recovery
                                    .health_ttl_ms
                                    .checked_mul(1_000_000)
                                    .ok_or("delivery bound overflow")?
                        {
                            // Private evidence is never shed: the connection is
                            // replaced and the account reconciled afresh.
                            session.disconnect(&mut engine, true)?;
                            if let Some(driver) = &mut driver {
                                driver.reset_recovery(&mut engine)?;
                            }
                            restart_private.request(record.connection);
                            append_fault(
                                &journal,
                                &alerts,
                                Evidence::Fault {
                                    private: true,
                                    reason: "input delivery deadline exceeded".into(),
                                },
                            )?;
                            runlog.emit(
                                Log::new(Category::Connection, Reason::ReconnectDeliveryDeadline)
                                    .stream(true)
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
                            "reference_heartbeat" => Ok(()),
                            "reference_disconnect" => session.reference_lost(
                                &mut engine,
                                "reference_connection_lost",
                                now,
                            ),
                            // A reference frame the core refuses only makes
                            // the quote unknown; the traded book is untouched.
                            "reference" => match raw.map(|raw| {
                                session.reference_at(
                                    &mut engine,
                                    &record.symbol,
                                    raw,
                                    record.receive_ns,
                                    now,
                                )
                            }) {
                                Some(Err(reason)) => {
                                    runlog.emit(
                                        Log::new(Category::Connection, Reason::ApplyFailed)
                                            .stream(false)
                                            .detail(&format!("reference: {reason}")),
                                    );
                                    session.reference_lost(&mut engine, &reason, now)
                                }
                                _ => Ok(()),
                            },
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
                        if record.kind == "public"
                            && public_resubscribe_required(engine.state(), record.receive_ns)
                            && restart_public.request(record.connection)
                        {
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
                        // No commit here (PR 87): each journal commits on its
                        // own when a group bound is reached at an append
                        // (`Journal::append_deferred`), the batch is committed
                        // at its end, and every send's durable attempt commits
                        // all before it, raw evidence first (`bind_evidence`).
                        if let Err(reason) = applied {
                            let private = record.kind.starts_with("private");
                            runlog.emit(
                                Log::new(Category::Connection, Reason::ApplyFailed)
                                    .stream(private)
                                    .epoch(record.connection.into())
                                    .detail(&reason),
                            );
                            if record.kind == "private" {
                                restart_private.request(record.connection);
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
                            append_fault(
                                &journal,
                                &alerts,
                                Evidence::Fault {
                                    private: record.kind.starts_with("private"),
                                    reason,
                                },
                            )?;
                        }
                    }
                    Err((private, reason)) => {
                        commit(&journal, &mut engine)?;
                        runlog.emit(
                            Log::new(Category::Connection, Reason::StreamWorkerExhausted)
                                .stream(private)
                                .detail(&reason),
                        );
                        session.disconnect(&mut engine, private)?;
                        append_fault(&journal, &alerts, Evidence::Fault { private, reason })?;
                        failures += 1;
                        return Err(
                            "stream worker exhausted; service remains recovery-locked".into()
                        );
                    }
                }
            }
            // The batch is durable before the model, the driver, the control
            // socket or the next turn can act on it. A turn that drained
            // nothing has no batch: what earlier turns derived waits for the
            // next batch, a durable record or DERIVED_COMMIT_BOUND (an idle
            // turn's commit was an fsync of model ticks only, several per
            // batch on the Tokyo server).
            latency.record_batch(drained);
            if drained > 0 || checkpoint_cut {
                let committing = Instant::now();
                commit(&journal, &mut engine)?;
                latency.record_since(Stage::WalCommit, committing);
            }
            // The evidence journal's age bound is back for what arrives
            // outside a batch; the core's stays held: what the service
            // derives between batches (model ticks, derived health) has no
            // external effect, and becomes durable with the next batch's
            // commit, any durable record (every send's attempt first), or at
            // DERIVED_COMMIT_BOUND below, not with an fsync of its own every
            // maximum_age_ms of idle time.
            journal.with(|j| {
                j.hold_age(false);
                Ok(())
            })?;
            // An order write not yet at its socket is checked once against
            // what this batch committed; a record alone never revokes it.
            if drained > 0
                && let Some(driver) = &mut driver
            {
                driver.revalidate_pending(&mut engine, &session)?;
                // Health derived for the check is durable like the rest
                // (nothing pending: no fsync).
                commit(&journal, &mut engine)?;
            }
            if let Some(keep) = config.evidence_wal_retained_segments {
                let (archived, notes) = journal.with(|j| {
                    if j.sealed_segments() > keep + 1 {
                        let archived = j.archive_sealed(keep);
                        return Ok((archived, j.take_archive_notes()));
                    }
                    Ok((Ok(Vec::new()), Vec::new()))
                })?;
                log_archive_notes(&runlog, &notes);
                let archived = archived?;
                compressor.submit(&runlog, &archived);
                if !archived.is_empty() {
                    retire(&runlog, &config.evidence_wal, None);
                }
            }
            if engine.checkpoint_due() {
                let started = Instant::now();
                match engine.checkpoint() {
                    Ok(report) => {
                        runlog.emit(
                            Log::new(Category::Wal, Reason::CoreCheckpoint)
                                .wal_seq(engine.state().sequence)
                                .value("record", report.sequence)
                                .value("bytes", report.bytes)
                                .value("archived", report.archived.len() as u64)
                                .value("removed", report.removed.len() as u64)
                                .value(
                                    "elapsed_us",
                                    u64::try_from(started.elapsed().as_micros())
                                        .unwrap_or(u64::MAX),
                                ),
                        );
                        log_removed_temporaries(&runlog, &report.removed_temporaries);
                        log_archive_notes(&runlog, &report.archive_notes);
                        compressor.submit(&runlog, &report.archived);
                        if !report.archived.is_empty() {
                            retire(&runlog, &config.core_wal, Some(&engine));
                        }
                    }
                    // A missing checkpoint only leaves the WAL to grow toward
                    // its budget; a failed commit has poisoned the journal
                    // and the next durable record stops the service.
                    Err(reason) => runlog.emit(
                        Log::new(Category::Wal, Reason::CoreCheckpointFailed)
                            .wal_seq(engine.state().sequence)
                            .detail(&reason),
                    ),
                }
            }
            // The host may have slept while this turn drained its batch: the
            // model and the driver must not act on what was read before the
            // jump. The jump is handled at the start of the next turn. The
            // rest of the turn uses this same wall reading.
            let wall_now = wall();
            if !clock.before_tick(
                u64::try_from(origin.elapsed().as_nanos()).map_err(|_| "service clock overflow")?,
                wall_now,
            ) {
                continue;
            }
            let now = base_ns
                .checked_add(
                    u64::try_from(origin.elapsed().as_nanos())
                        .map_err(|_| "reactor clock overflow")?,
                )
                .ok_or("reactor clock overflow")?;
            // The fee gate's schedule is valid by the wall clock, which the
            // kernel cannot see: checked every turn, latched for the run.
            if let Some(reason) = fee_schedule_lapse(&config.binding, wall_now / 1_000_000)
                && session.expire_fee_schedule(&mut engine, &reason, now)?
            {
                commit(&journal, &mut engine)?;
                runlog.emit(
                    Log::new(Category::Gate, Reason::FeeScheduleExpired)
                        .wal_seq(engine.state().sequence)
                        .value(
                            "expires_ms",
                            config
                                .binding
                                .contract
                                .fee_schedule
                                .as_ref()
                                .and_then(|f| f.expires_ms)
                                .unwrap_or(0),
                        )
                        .detail(&reason),
                );
                alerts.emit(
                    crate::alerts::Kind::FeeScheduleExpired,
                    &reason,
                    Some(engine.state().sequence),
                );
            }
            let no_backlog = drained < config.maximum_batch_records && !checkpoint_cut;
            if no_backlog
                && shutdown_deadline.is_none()
                && !config.execution.as_ref().is_some_and(|e| e.emergency_only)
            {
                session.tick_model(&mut engine, now)?;
            }
            if engine
                .pending_age()
                .is_some_and(|age| age >= DERIVED_COMMIT_BOUND)
            {
                commit(&journal, &mut engine)?;
            }
            for shadow in session.take_shadow_proposals() {
                use crate::runlog::{Category, Event as Log, Reason};
                runlog.emit(match &shadow.proposal {
                    Ok(p) => {
                        let money = |v: f64| (v * 1e6).round() as i128;
                        let mut event = Log::new(Category::Model, Reason::ShadowProposal)
                            .wal_seq(engine.state().sequence)
                            .value("now_ns", shadow.now_ns)
                            .value("receive_ns", shadow.receive_ns)
                            .value("compute_ns", shadow.compute_ns)
                            .value("commands", p.plan.commands.len() as u64)
                            .value("mode", p.decision.state.mode as u64)
                            .value("value_micro", money(p.decision.value))
                            .value(
                                "next_review_ns",
                                (p.decision.next_review * 1e9).round() as i128,
                            )
                            .detail(&format!("{:?}", p.decision.choice));
                        if let Some(a) = p.decision.advantage {
                            event = event.value("advantage_micro", money(a));
                        }
                        event
                    }
                    Err(reason) => Log::new(Category::Model, Reason::ShadowProposalFailed)
                        .value("now_ns", shadow.now_ns)
                        .detail(reason),
                });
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
            if let Some(log) = &mut experiment_log {
                log.observe(&runlog, engine.state(), now);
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
                append_fault(
                    &journal,
                    &alerts,
                    Evidence::Fault {
                        private: true,
                        reason,
                    },
                )?;
                failures += 1;
                return Err("scheduler driver lost authority or failed; service stopped".into());
            }
            if driver.as_ref().is_some_and(|d| d.bootstrapped()) {
                gate.store(true, Ordering::Relaxed);
            }
            watch.observe(&runlog, engine.state(), now);
            alert_watch.observe(&alerts, engine.state());
            latency.record_fsyncs(engine.journal_fsyncs(), journal.with(|j| Ok(j.fsyncs()))?);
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
    note_overload(&runlog, &mut overload_pending, overload_dropped);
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
        alert_watch.observe(&alerts, engine.state());
        let committed = commit(&journal, &mut engine);
        result?;
        committed?;
        journal.append(&Evidence::Stopped {
            clean: clean_shutdown,
        })?;
        Ok(Report {
            repaired_tails,
            clean_shutdown,
            records,
            failures,
            shed_records: dropped,
            clock_jumps,
            core_sequence: engine.state().sequence,
            position: engine.state().ledger.position,
            halted: engine.state().halted.iter().cloned().collect(),
        })
    })();
    compressor.finish();
    latency.flush(&runlog);
    watch.observe(&runlog, engine.state(), engine.state().clock_ns);
    alert_watch.observe(&alerts, engine.state());
    if let Err(reason) = &report {
        alerts.emit(
            crate::alerts::Kind::ServiceError,
            reason,
            Some(engine.state().sequence),
        );
    }
    if let (Some(guard), Some(sink)) = (alerts_guard, &config.alerts) {
        // Bounded: a stuck command cannot hold the process past its timeout.
        if guard
            .finish(Duration::from_millis(sink.command_timeout_ms + 1_000))
            .is_none()
        {
            eprintln!(
                "alert sink did not finish; {} alerts dropped",
                alerts.dropped()
            );
        }
    }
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
/// The start of a stop (stop file or duration): this run's own
/// `shutdown_requested` halt, which no reconciliation of this run may clear
/// (only the halt the previous run left may be cleared that way), and the
/// driver switched to the exit.
fn begin_stop(
    engine: &mut Engine,
    session: &mut Session,
    driver: Option<&mut crate::driver::Driver>,
) -> Result<()> {
    session.set_clear_shutdown_on_reconcile(false);
    engine.apply(Event::Trip {
        reason: mm_core::engine::SHUTDOWN_HALT.into(),
    })?;
    if let Some(driver) = driver {
        driver.begin_shutdown(engine)?;
    }
    Ok(())
}
/// How the previous run ended, from the final record of the evidence WAL.
/// After a clean stop its `shutdown_requested` halt is expected, not an
/// incident: a service without account access (no `private`, no
/// `execution`) clears it at once, since the kernel holds no exposure; any
/// other service keeps it until its first complete reconciliation. After
/// any other ending the halt stays latched and an alert says so.
fn resume_after_stop(
    config: &ConfigFile,
    last_stop: Option<(u64, bool)>,
    engine: &mut Engine,
    session: &mut Session,
    runlog: &crate::runlog::RunLog,
    alerts: &crate::alerts::Alerts,
    alert_watch: &mut crate::alerts::Watch,
) -> Result<()> {
    use crate::runlog::{Category, Event as Log, Reason};
    use mm_core::engine::SHUTDOWN_HALT;
    let latched = engine.state().halted.contains(SHUTDOWN_HALT);
    let sequence = engine.state().sequence;
    match last_stop {
        Some((evidence_sequence, true)) => {
            let public_only = !config.private && config.execution.is_none();
            let mut event = Log::new(Category::Process, Reason::ResumeAfterCleanStop)
                .wal_seq(sequence)
                .value("evidence_seq", evidence_sequence);
            if latched && public_only {
                match engine.apply(Event::ClearCleanShutdown { evidence_sequence }) {
                    Ok(_) => event = event.value("cleared", 1),
                    Err(reason) => event = event.value("cleared", 0).detail(&reason),
                }
            } else if latched {
                session.set_clear_shutdown_on_reconcile(true);
                alert_watch.expect_initial(SHUTDOWN_HALT);
                event = event
                    .value("cleared", 0)
                    .detail("cleared by the first complete reconciliation");
            }
            runlog.emit(event);
        }
        ending => {
            let reason = match ending {
                Some((evidence_sequence, _)) => format!(
                    "previous run stopped without settling (evidence record {evidence_sequence})"
                ),
                None => "previous run ended without a stop record (crash, kill or error)".into(),
            };
            let reason = if latched {
                format!("{reason}; {SHUTDOWN_HALT} stays latched")
            } else {
                reason
            };
            runlog.emit(
                Log::new(Category::Process, Reason::ResumeAfterUncleanStop)
                    .wal_seq(sequence)
                    .detail(&reason),
            );
            alerts.emit(crate::alerts::Kind::UncleanRestart, &reason, Some(sequence));
        }
    }
    Ok(())
}
fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn log_removed_temporaries(runlog: &crate::runlog::RunLog, removed: &[PathBuf]) {
    use crate::runlog::{Category, Event as Log, Reason};
    for path in removed {
        runlog.emit(
            Log::new(Category::Wal, Reason::CheckpointTemporaryRemoved).detail(&file_name(path)),
        );
    }
}
/// A segment whose archive name was taken: already archived, or kept
/// beside another chain's segment under a suffixed name.
fn log_archive_notes(runlog: &crate::runlog::RunLog, notes: &[mm_core::journal::ArchiveNote]) {
    use crate::runlog::{Category, Event as Log, Reason};
    for note in notes {
        let event = match &note.stored {
            None => Log::new(Category::Wal, Reason::ArchiveAlreadyArchived)
                .detail(&file_name(&note.existing)),
            Some(stored) => Log::new(Category::Wal, Reason::ArchiveNameConflict).detail(&format!(
                "{} kept as {}",
                file_name(&note.existing),
                file_name(stored)
            )),
        };
        runlog.emit(event.value("segment", note.index));
    }
}
/// Raw evidence is durable before any core record derived from it, and so
/// before every send that follows a durable core record: every core fsync,
/// including one a group bound starts inside a core append, first commits the
/// evidence WAL.
fn bind_evidence(
    engine: &mut Engine,
    journal: &EvidenceLog,
    group: Option<GroupCommit>,
) -> Result<()> {
    let barrier = journal.clone();
    engine.set_journal_barrier(Box::new(move || barrier.with(|j| j.commit())));
    engine.set_group_commit(group)
}
/// An evidence fault, journaled, then sent to the alert sink.
fn append_fault(
    journal: &EvidenceLog,
    alerts: &crate::alerts::Alerts,
    fault: Evidence,
) -> Result<u64> {
    let appended = journal.append(&fault);
    if let Evidence::Fault { reason, .. } = &fault {
        alerts.fault(reason);
    }
    appended
}
/// Evidence first: the core barrier would do it too, but the evidence WAL may
/// hold records the core has not turned into its own yet.
fn commit(journal: &EvidenceLog, engine: &mut Engine) -> Result<()> {
    journal.with(|j| j.commit())?;
    engine.commit_pending()
}
/// Whether the book left by a committed `public` record needs a fresh
/// subscription: it is invalid, or not usable even at the instant the record
/// was read from the socket.
///
/// Judged at the record's receive time, not at apply time. A record applied
/// late is a processing backlog: the connection carried it in time and a new
/// subscription cannot make the service faster. The book is still stale at
/// apply time, so the gate admits no risk on it; the backlog itself is bounded
/// by the execution delivery deadline and the bounded ingress queue.
pub fn public_resubscribe_required(state: &mm_core::engine::State, receive_ns: u64) -> bool {
    state.book.invalid.is_some()
        || state
            .system_health
            .as_ref()
            .is_none_or(|h| !h.book.is_usable(receive_ns))
}
/// Why the bound fee schedule is not in effect at wall time `wall_ms`, if it
/// is not: expired, or (the wall clock stepped back) not yet effective.
pub(crate) fn fee_schedule_lapse(binding: &Binding, wall_ms: u64) -> Option<String> {
    let fees = binding.contract.fee_schedule.as_ref()?;
    if let Some(expires) = fees.expires_ms.filter(|e| *e <= wall_ms) {
        return Some(format!(
            "fee schedule version {} expired at {expires} ms; new quotes are held and \
             resting quotes withdrawn until a restart with a schedule in effect",
            fees.version
        ));
    }
    (fees.effective_ms > wall_ms).then(|| {
        format!(
            "fee schedule version {} is not in effect before {} ms; new quotes are held \
             and resting quotes withdrawn until a restart with a schedule in effect",
            fees.version, fees.effective_ms
        )
    })
}
/// Operator instructions for `clear_request_cooldown`, printed with its result.
pub const CLEAR_COOLDOWN_GUIDE: &str = "Releases a persisted rate-limit cooldown so the \
service may send requests again. Use it only when the venue limit is known to be lifted: the \
cooldown's end has passed at the venue, or the venue confirmed the IP ban is over. Requests \
during a ban lengthen it. Stop the service first (this command needs the core WAL's writer \
lock). Read the recorded end from the service's refusal (`cooldown is recorded until server \
time <ms>`) and pass exactly that value with --blocked-until-ms, with a --note saying why the \
limit is known to be lifted. Refused while compliance_halt.json exists. The release is a core \
WAL record (ClearRequestCooldown, with the note), a runlog event request_cooldown_cleared and a \
cooldown_cleared alert. The next throttle starts its cooldown from the first step again.";
/// What `clear_request_cooldown` released.
#[derive(Debug, Serialize)]
pub struct CooldownCleared {
    pub cleared: bool,
    pub blocked_until_ms: u64,
    pub wal_seq: u64,
    pub note: String,
    pub guide: &'static str,
}
/// Offline operator release of a persisted rate-limit cooldown (see
/// `CLEAR_COOLDOWN_GUIDE`). The service must be stopped: the core WAL is
/// resumed under its writer lock, strictly (a torn tail is refused, not
/// repaired), and the release appended as `Event::ClearRequestCooldown`.
/// Nothing is sent to any venue.
pub fn clear_request_cooldown(
    config: &ConfigFile,
    blocked_until_ms: u64,
    note: &str,
) -> Result<CooldownCleared> {
    use crate::runlog::{Category, Event as Log, Reason};
    config.binding.validate()?;
    // A compliance halt is not a rate limit; it has its own release.
    crate::network::halt_file_refusal(&state_dir(config))?;
    if let Some(sink) = &config.alerts {
        sink.validate()?;
    }
    let mut engine = Engine::resume_report(
        &config.core_wal,
        config.maximum_record_bytes,
        mm_core::journal::TailPolicy::Strict,
    )?
    .engine;
    config.binding.check_state(engine.state())?;
    engine.apply(Event::ClearRequestCooldown {
        blocked_until_ms,
        note: note.to_owned(),
    })?;
    engine.commit_pending()?;
    let wal_seq = engine.state().sequence;
    let detail = format!("cleared cooldown until {blocked_until_ms} ms: {note}");
    if let Some(runlog) = &config.runlog {
        match crate::runlog::start(
            runlog,
            Instant::now(),
            wall_ns(),
            crate::runlog::Meta {
                version: env!("CARGO_PKG_VERSION"),
                config_hash: crate::hash(&serde_json::to_vec(config).unwrap_or_default()),
                pid: std::process::id(),
            },
        ) {
            Ok((log, guard)) => {
                log.emit(
                    Log::new(Category::Gate, Reason::RequestCooldownCleared)
                        .wal_seq(wal_seq)
                        .value("blocked_until_ms", blocked_until_ms)
                        .detail(&detail),
                );
                let _ = guard.finish(Duration::from_secs(2));
            }
            Err(reason) => eprintln!("run log unavailable: {reason}"),
        }
    }
    if let Some(sink) = &config.alerts {
        let (alerts, guard) = crate::alerts::start(
            sink,
            config.binding.venue.name(),
            &config.binding.contract.identity.instrument,
        )?;
        alerts.emit(crate::alerts::Kind::CooldownCleared, &detail, Some(wal_seq));
        let _ = guard.finish(Duration::from_secs(2));
    }
    Ok(CooldownCleared {
        cleared: true,
        blocked_until_ms,
        wal_seq,
        note: note.to_owned(),
        guide: CLEAR_COOLDOWN_GUIDE,
    })
}
/// Operator instructions for `clear_operator_halt`, printed with its result.
pub const CLEAR_OPERATOR_HALT_GUIDE: &str = "Releases external_algo_order or margin_call, the \
two halts no reconciliation clears, after the operator checked the account at the venue: for \
external_algo_order that no conditional, algo, strategy or grid order of the account remains \
and whoever placed them is stopped; for margin_call that the margin ratio is back where the \
mandate allows. Stop the service first (this command needs the core WAL's writer lock). Pass \
the halt with --halt and again with --confirm-halt, and a --note saying what was checked. Any \
other halt is refused. Refused while compliance_halt.json exists. The release is a core WAL \
record (ClearOperatorHalt, with the note) and a runlog event operator_halt_cleared; it also \
latches reconciliation_required, so after --resume no new risk is taken before a complete \
reconciliation without issues.";
/// What `clear_operator_halt` released.
#[derive(Debug, Serialize)]
pub struct OperatorHaltCleared {
    pub cleared: bool,
    pub halt: String,
    pub wal_seq: u64,
    pub note: String,
    pub guide: &'static str,
}
/// Offline operator release of `external_algo_order` or `margin_call`
/// (see `CLEAR_OPERATOR_HALT_GUIDE`). The service must be stopped: the core
/// WAL is resumed under its writer lock, strictly, and the release appended
/// as `Event::ClearOperatorHalt`, which the kernel refuses for any other
/// halt. `confirm` must repeat `halt`. Nothing is sent to any venue.
pub fn clear_operator_halt(
    config: &ConfigFile,
    halt: &str,
    confirm: &str,
    note: &str,
) -> Result<OperatorHaltCleared> {
    use crate::runlog::{Category, Event as Log, Reason};
    config.binding.validate()?;
    if halt != confirm {
        return Err(format!(
            "--confirm-halt ({confirm}) does not repeat --halt ({halt}); nothing was cleared"
        ));
    }
    if !mm_core::engine::OPERATOR_CLEARED_HALTS.contains(&halt) {
        return Err(format!(
            "halt {halt} is not released by an operator (only {}); nothing was cleared",
            mm_core::engine::OPERATOR_CLEARED_HALTS.join(", ")
        ));
    }
    crate::network::halt_file_refusal(&state_dir(config))?;
    let mut engine = Engine::resume_report(
        &config.core_wal,
        config.maximum_record_bytes,
        mm_core::journal::TailPolicy::Strict,
    )?
    .engine;
    config.binding.check_state(engine.state())?;
    engine.apply(Event::ClearOperatorHalt {
        reason: halt.to_owned(),
        note: note.to_owned(),
    })?;
    engine.commit_pending()?;
    let wal_seq = engine.state().sequence;
    if let Some(runlog) = &config.runlog {
        match crate::runlog::start(
            runlog,
            Instant::now(),
            wall_ns(),
            crate::runlog::Meta {
                version: env!("CARGO_PKG_VERSION"),
                config_hash: crate::hash(&serde_json::to_vec(config).unwrap_or_default()),
                pid: std::process::id(),
            },
        ) {
            Ok((log, guard)) => {
                log.emit(
                    Log::new(Category::Gate, Reason::OperatorHaltCleared)
                        .wal_seq(wal_seq)
                        .detail(&format!("cleared {halt}: {note}")),
                );
                let _ = guard.finish(Duration::from_secs(2));
            }
            Err(reason) => eprintln!("run log unavailable: {reason}"),
        }
    }
    Ok(OperatorHaltCleared {
        cleared: true,
        halt: halt.to_owned(),
        wal_seq,
        note: note.to_owned(),
        guide: CLEAR_OPERATOR_HALT_GUIDE,
    })
}
/// Directory holding `compliance_halt.json`: next to the core WAL.
pub fn state_dir(config: &ConfigFile) -> PathBuf {
    match config.core_wal.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}
/// Longest a core record the service derived between ingress batches (a
/// model tick, derived health) waits for its fsync when no batch, durable
/// record or group bound commits it first.
const DERIVED_COMMIT_BOUND: Duration = Duration::from_secs(1);
/// A record of the traded instrument's public connection (not private, not
/// the read-only reference stream).
fn is_public_record(kind: &str) -> bool {
    !kind.starts_with("private") && !kind.starts_with("reference")
}
/// See `ConfigFile::account_check`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountCheckConfig {
    /// The owner's statement that the API key cannot withdraw and is
    /// IP-restricted (`account_check::KeyAttestation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<crate::account_check::KeyAttestation>,
}
/// A model release referenced from the service config by path and hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFile {
    pub path: PathBuf,
    /// sha256 of the file's bytes (lower-case hex).
    pub sha256: String,
    /// Byte bound of the file (default [`DEFAULT_RELEASE_FILE_BYTES`]).
    #[serde(default = "default_release_file_bytes")]
    pub maximum_bytes: u64,
}
/// Default byte bound of a release file: 512 MiB (a calibrated release is
/// expected at 30 to 50 MB; the 40 GB of ruling 3 is the build's memory).
pub const DEFAULT_RELEASE_FILE_BYTES: u64 = 512 << 20;
fn default_release_file_bytes() -> u64 {
    DEFAULT_RELEASE_FILE_BYTES
}
/// Reads the release `file` names, streaming: the bytes are hashed as the
/// JSON is parsed, never held whole beside the parsed release, and the
/// release is refused unless the whole file is within its bound and has
/// its sha256. Offline tools and the service load a release through here.
pub fn load_release_file(file: &ReleaseFile) -> Result<crate::observation_bridge::ModelRelease> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    struct Hashing<R> {
        inner: R,
        hash: Sha256,
        bytes: u64,
    }
    impl<R: Read> Read for Hashing<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.hash.update(&buf[..n]);
            self.bytes += n as u64;
            Ok(n)
        }
    }
    let what = |e: &dyn std::fmt::Display| format!("model release file: {e}");
    let opened = std::fs::File::open(&file.path).map_err(|e| what(&e))?;
    let mut reader = Hashing {
        inner: std::io::BufReader::new(opened).take(file.maximum_bytes + 1),
        hash: Sha256::new(),
        bytes: 0,
    };
    let parsed: std::result::Result<crate::observation_bridge::ModelRelease, String> = {
        let mut de = serde_json::Deserializer::from_reader(&mut reader);
        serde::Deserialize::deserialize(&mut de)
            .and_then(|release| de.end().map(|()| release))
            .map_err(|e| what(&e))
    };
    // The bound first: a parse cut off by it is a bound error.
    if reader.bytes > file.maximum_bytes {
        return Err("model release file exceeds its byte bound".into());
    }
    let release = parsed?;
    std::io::copy(&mut reader, &mut std::io::sink()).map_err(|e| what(&e))?;
    if reader.bytes > file.maximum_bytes {
        return Err("model release file exceeds its byte bound".into());
    }
    let digest: String = reader
        .hash
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if digest != file.sha256 {
        return Err("model release file does not match its sha256".into());
    }
    release.validate()?;
    Ok(release)
}
fn read_bounded_file(path: &Path, maximum_bytes: u64, what: &str) -> Result<Vec<u8>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .map_err(|e| format!("{what}: {e}"))?
        .take(maximum_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{what}: {e}"))?;
    if bytes.len() as u64 > maximum_bytes {
        return Err(format!("{what} exceeds byte bound"));
    }
    Ok(bytes)
}
pub fn load(path: &Path, maximum_bytes: usize) -> Result<ConfigFile> {
    let bytes = read_bounded_file(path, maximum_bytes as u64, "service config")?;
    let mut config: ConfigFile = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    if let Some(file) = config.model_release_file.take() {
        if config.model_release.is_some() {
            return Err("model_release and model_release_file are exclusive".into());
        }
        config.model_release = Some(load_release_file(&file)?);
    }
    Ok(config)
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
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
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

#[cfg(test)]
mod safe_exit_tests {
    // g3-28: an execution service without a usable reduce-only exit is
    // refused at startup, not discovered in an emergency.
    #[test]
    fn execution_requires_a_verified_reduce_capability() {
        let mut config = demo_execution();
        config.validate().unwrap();
        for contract in [&mut config.core.contract, &mut config.binding.contract] {
            contract.capabilities.cancel = false;
            contract.capabilities.reduce_only_limit = false;
        }
        assert!(config.validate().is_err());
        for contract in [&mut config.core.contract, &mut config.binding.contract] {
            contract.capabilities.cancel = true;
            contract.capabilities.reduce_only_limit = true;
        }
        config.validate().unwrap();
    }

    /// The checked-in execution example (`archive/kraken/examples/kraken-demo-execution.json`).
    pub(super) fn demo_execution() -> super::ConfigFile {
        serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-demo-execution.json"
        ))
        .unwrap()
    }

    fn execution(health_ttl_ms: u64, emergency_only: bool) -> super::ConfigFile {
        let mut config = demo_execution();
        let execution = config.execution.as_mut().unwrap();
        execution.emergency_only = emergency_only;
        execution.recovery.health_ttl_ms = health_ttl_ms;
        config
    }

    // Review 2 §2: with execution, the 20 s feed TTL of the example is only a
    // liveness proof. Market freshness rests on the model release's
    // maximum_market_age_ns and the delivery deadline recovery.health_ttl_ms,
    // so both are required and bounded before the service may start.
    #[test]
    fn execution_requires_bounded_market_age_and_delivery_deadline() {
        let config = execution(super::MAXIMUM_EXECUTION_DELIVERY_MS, true);
        config.validate().unwrap();
        let refused = execution(super::MAXIMUM_EXECUTION_DELIVERY_MS + 1, true)
            .validate()
            .unwrap_err();
        assert!(refused.contains("recovery.health_ttl_ms"), "{refused}");
        // Quoting without a released model has no market age bound at all.
        let refused = execution(super::MAXIMUM_EXECUTION_DELIVERY_MS, false)
            .validate()
            .unwrap_err();
        assert!(refused.contains("maximum_market_age_ns"), "{refused}");
        let execution = config.execution.as_ref().unwrap();
        let fresh = super::MAXIMUM_EXECUTION_MARKET_AGE_NS;
        super::validate_execution_freshness(execution, Some(fresh)).unwrap();
        let refused = super::validate_execution_freshness(execution, Some(fresh + 1)).unwrap_err();
        assert!(refused.contains("maximum_market_age_ns"), "{refused}");
        // The example release build allows 60 s: refused with execution.
        let build: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/release-build-kraken.json"
        ))
        .unwrap();
        let age = build["maximum_market_age_ns"].as_u64().unwrap();
        assert!(super::validate_execution_freshness(execution, Some(age)).is_err());
    }

    #[test]
    fn the_clock_check_interval_defaults_to_five_minutes_and_must_be_positive() {
        let mut config = demo_execution();
        assert_eq!(
            config.execution.as_ref().unwrap().clock_check_interval_ms,
            300_000
        );
        config.execution.as_mut().unwrap().clock_check_interval_ms = 0;
        let refused = config.validate().unwrap_err();
        assert!(refused.contains("clock_check_interval_ms"), "{refused}");
    }

    /// Renewals every 3300 ms are at most 60000 / 3300 + 1 = 19 per minute:
    /// at a cost of 1 they fit half of the example's 100 per minute, at 3
    /// (57) they do not. Binance: countdownCancelAll weighs 10 of 2400 per
    /// minute (190). An interval that cannot absorb two lost renewals is
    /// refused as well.
    #[test]
    fn deadman_renewals_must_fit_half_the_request_budget() {
        let service: super::ConfigFile = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        let mut core = service.core.clone();
        assert_eq!(core.safety_policy.renewal_interval_ms, Some(3_300));
        super::deadman_request_load(&core).unwrap();
        core.requests
            .command_costs
            .get_mut("deadman")
            .unwrap()
            .insert("account".into(), 3);
        let refused = super::deadman_request_load(&core).unwrap_err();
        assert!(refused.contains("deadman renewals"), "{refused}");
        let mut binance = service.core.clone();
        binance.requests.budget.limits.insert(
            "x-mbx-used-weight-1m".into(),
            mm_core::request_budget::Limit {
                window_ms: 60_000,
                capacity: 2_400,
            },
        );
        binance
            .requests
            .command_costs
            .get_mut("deadman")
            .unwrap()
            .insert("x-mbx-used-weight-1m".into(), 10);
        super::deadman_request_load(&binance).unwrap();
        let mut config = demo_execution();
        config.validate().unwrap();
        config.core.safety_policy.renewal_interval_ms = Some(3_301);
        assert!(config.validate().is_err());
    }
}

#[cfg(test)]
mod execution_timing_tests {
    //! Audit 2026-11-11 (P1): the deadman renewal was refused with a fatal
    //! error whenever `now + maximum_admission_ms` reached a health deadline,
    //! and no execution configuration could avoid that: health lasts at most
    //! 5000 ms while the admission bound covers the 10000 ms request timeout.
    //! Configuration-level and simulated evidence only, not verified on a
    //! live venue.
    use super::safe_exit_tests::demo_execution;
    use mm_core::engine::AccountHealth;

    const MS: u64 = 1_000_000;

    fn refused(config: &super::ConfigFile, needles: &[&str]) {
        let error = config.validate().unwrap_err();
        for needle in needles {
            assert!(error.contains(needle), "{needle} not named in: {error}");
        }
    }

    /// Found by the loopback end-to-end runs: an execution run's stream
    /// workers have the broker admit every connect, message, Binance listen
    /// key and depth snapshot through the request budget
    /// (`mm_core::service::Kind`). A cost missing from `command_costs` made
    /// every connection fail ("missing service request costs") while the
    /// configuration passed validation. Loopback evidence only.
    #[test]
    fn every_stream_request_kind_of_the_venue_needs_a_cost() {
        let dir = tempfile::tempdir().unwrap();
        let cases = [
            (demo_execution(), vec!["ws_connect", "ws_message"]),
            (
                crate::driver_e2e_tests::config(dir.path()),
                vec!["ws_connect", "ws_message", "public_read", "listen_key"],
            ),
        ];
        for (config, kinds) in cases {
            config.validate().unwrap();
            for kind in kinds {
                let mut missing: super::ConfigFile =
                    serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap();
                missing.core.requests.command_costs.remove(kind);
                refused(&missing, &[&format!("missing {kind} request costs")]);
            }
        }
    }

    #[test]
    fn the_demo_execution_example_passes_every_check() {
        let config = demo_execution();
        config.validate().unwrap();
        let execution = config.execution.as_ref().unwrap();
        assert!(execution.emergency_only, "the example never quotes");
        assert_eq!(config.binding.environment, crate::Environment::Demo);
        super::validate_execution_timing(&config, execution).unwrap();
    }

    /// The audit's combination: the service example's 10000 ms request
    /// timeout and 15000 ms ping with the longest allowed health.
    #[test]
    fn the_audited_combination_is_refused_and_names_both_values() {
        let mut config = demo_execution();
        config.timeout_ms = 10_000;
        refused(
            &config,
            &["maximum_admission_ms (1000)", "timeout_ms (10000)"],
        );
        let execution = config.execution.as_mut().unwrap();
        execution.maximum_admission_ms = 10_000;
        execution.lease_ms = 40_000;
        refused(
            &config,
            &["maximum_admission_ms (10000)", "health_ttl_ms (5000)"],
        );
        let mut config = demo_execution();
        config.ping_interval_ms = 15_000;
        config.silence_timeout_ms = 45_000;
        refused(
            &config,
            &["ping_interval_ms (15000)", "health_ttl_ms (5000)"],
        );
        let mut config = demo_execution();
        config.ping_interval_ms = 2_000;
        refused(
            &config,
            &["maximum_cycle_ms (2000)", "ping_interval_ms (2000)"],
        );
    }

    /// Review 7 (C1): the Binance execution example (demo, emergency_only,
    /// light refreshes between spaced full cycles) passes every check, at
    /// the documented venue weights too. Not verified live.
    #[test]
    fn the_binance_demo_execution_example_passes_every_check() {
        let config: super::ConfigFile = serde_json::from_str(include_str!(
            "../../../examples/binance-demo-execution.json"
        ))
        .unwrap();
        config.validate().unwrap();
        assert_eq!(config.binding.venue, crate::Venue::Binance);
        assert_eq!(config.binding.environment, crate::Environment::Demo);
        let execution = config.execution.as_ref().unwrap();
        assert!(execution.emergency_only);
        let loads = crate::request_load::loads(
            &config.binding,
            &execution.recovery,
            config.core.safety_policy.renewal_interval_ms(),
        );
        // 61 × 12 + 7 × 73 + 1 × 20 + 20 × 10 = 1463 of the allowed 1800.
        assert_eq!(loads[0].total, 1_463, "{}", loads[0].describe());
        // Without light refreshes the same timing is far above the limit.
        let mut legacy: super::ConfigFile = serde_json::from_str(include_str!(
            "../../../examples/binance-demo-execution.json"
        ))
        .unwrap();
        legacy.execution.as_mut().unwrap().recovery.light = None;
        let error = legacy.validate().unwrap_err();
        assert!(error.contains("61 Full × 73"), "{error}");
        assert!(error.contains("allowed 1800"), "{error}");
    }

    /// Review 7 (C1): the Kraken example's previous recovery (a full cycle
    /// every 400 ms) is refused by the /history pool; with light refreshes
    /// and full cycles 45 s apart it fits.
    #[test]
    fn the_kraken_demo_needs_light_refreshes_for_its_history_pool() {
        let config = demo_execution();
        config.validate().unwrap();
        let mut legacy = demo_execution();
        legacy.execution.as_mut().unwrap().recovery.light = None;
        let error = legacy.validate().unwrap_err();
        assert!(
            error.contains("kraken /history (100 per 600000 ms)"),
            "{error}"
        );
        assert!(error.contains("1501 Full × 5 = 7505"), "{error}");
    }

    #[test]
    fn each_contradicting_pair_is_refused_and_named() {
        let mut config = demo_execution();
        config.execution.as_mut().unwrap().lease_ms = 3_000;
        refused(&config, &["lease_ms (3000)", "maximum_admission_ms (1000)"]);
        // One more millisecond of refresh than the health period allows.
        let mut config = demo_execution();
        config.execution.as_mut().unwrap().recovery.refresh_ms = 500;
        refused(
            &config,
            &[
                "health_ttl_ms (5000)",
                "refresh_ms (500)",
                "maximum_cycle_ms (2000)",
                "ping_interval_ms (500)",
                "maximum_admission_ms (1000)",
                "= 5000",
            ],
        );
        // The service example's synthetic budget (100 per minute) cannot
        // carry a recovery cycle every 400 ms.
        let mut config = demo_execution();
        config
            .core
            .requests
            .budget
            .limits
            .get_mut("account")
            .unwrap()
            .capacity = 100;
        refused(&config, &["refresh_ms (400)", "account (100 per 60000 ms)"]);
    }

    /// AccountHealth as `auto_recovery` commits it at `commit`: account and
    /// strategy (emergency only) health for one TTL, transport health from
    /// the last heartbeats.
    fn committed(commit: u64, heartbeat: u64, ttl: u64) -> AccountHealth {
        AccountHealth {
            observed_ns: commit,
            valid_until_ns: commit + ttl,
            mark_price: 1,
            equity: 0,
            free_margin: 0,
            position_equity: None,
            reconciled_position: 0,
            facts_version: 1,
            public_valid_until_ns: heartbeat + ttl,
            private_valid_until_ns: heartbeat + ttl,
            strategy_valid_until_ns: commit + ttl,
            transport_valid_until_ns: heartbeat + ttl,
            book_epoch: 1,
            book_sequence: 1,
        }
    }

    /// The renewals the driver may attempt between two recovery commits all
    /// fit, at the worst case the timing rule allows: heartbeats a full ping
    /// interval old at commit, and the next commit one refresh, one delayed
    /// start and one full cycle later. Spending the slack the rule leaves
    /// (a configuration it refuses) leaves a renewal that does not.
    #[test]
    fn steady_state_renewals_fit_the_health_of_a_valid_configuration() {
        let config = demo_execution();
        let execution = config.execution.as_ref().unwrap();
        let recovery = &execution.recovery;
        let ttl = recovery.health_ttl_ms * MS;
        let admission = execution.maximum_admission_ms * MS;
        let ping = config.ping_interval_ms * MS;
        let gap =
            (recovery.refresh_ms + execution.maximum_admission_ms + recovery.maximum_cycle_ms) * MS;
        let first_unfit = |extra: u64| {
            let mut commit = 10_000 * MS;
            for _ in 0..5 {
                let health = committed(commit, commit - ping - extra, ttl);
                let next = commit + gap;
                let mut t = commit;
                while t <= next {
                    if !crate::driver::deadman_write_fits(Some(&health), t, admission).unwrap() {
                        return Some(t - commit);
                    }
                    t += MS / 4;
                }
                commit = next;
            }
            None
        };
        assert_eq!(first_unfit(0), None);
        // What the rule leaves over: a heartbeat older by that much is what
        // `refresh_ms + 1` (refused) would cost.
        let slack = ttl - (gap + ping + admission);
        assert!(slack > 0);
        let unfit = first_unfit(slack).expect("a configuration at the bound must not fit");
        assert!(unfit <= gap);
    }

    /// Near the end of its health a renewal is not admitted; this is an
    /// answer, not an error, and the driver skips the renewal and refreshes
    /// health instead of stopping (`Driver::renewal_fits_health`).
    #[test]
    fn a_renewal_near_health_expiry_is_skipped_not_fatal() {
        let ttl = 5_000 * MS;
        let health = committed(1_000 * MS, 1_000 * MS, ttl);
        let fits = |t| crate::driver::deadman_write_fits(Some(&health), t, 1_000 * MS);
        assert!(fits(1_000 * MS).unwrap());
        assert!(fits(4_999 * MS - 1).unwrap());
        assert!(!fits(5_000 * MS).unwrap());
        assert!(!fits(7_000 * MS).unwrap());
        assert!(!crate::driver::deadman_write_fits(None, 0, 1).unwrap());
    }
}

#[cfg(test)]
mod stop_tests {
    use super::{ConfigFile, Event, Session};
    use mm_core::{contracts::SupportDomain, engine::Engine};
    use std::collections::BTreeMap;

    /// Review: no test failed with the clearing flag left on at the start
    /// of a stop. After a clean stop of a service with account access, the
    /// previous run's `shutdown_requested` halt is cleared by its first
    /// complete reconciliation; once this run begins its own stop, a
    /// reconciliation during the stop must leave this run's halt latched.
    #[test]
    fn a_stop_keeps_its_own_shutdown_halt_through_a_reconciliation() {
        for stopping in [false, true] {
            let config: ConfigFile = serde_json::from_str(include_str!(
                "../../../archive/kraken/examples/kraken-service.json"
            ))
            .unwrap();
            let dir = tempfile::tempdir().unwrap();
            let mut engine = Engine::create(
                &dir.path().join("core.wal"),
                config.core.clone(),
                config.maximum_record_bytes,
            )
            .unwrap();
            config.binding.bind_engine(&mut engine).unwrap();
            let mut session =
                Session::new(config.binding.clone(), &engine, SupportDomain::default()).unwrap();
            // As `resume_after_stop` leaves it after a clean stop.
            engine
                .apply(Event::Trip {
                    reason: mm_core::engine::SHUTDOWN_HALT.into(),
                })
                .unwrap();
            engine.apply(Event::Restart).unwrap();
            session.set_clear_shutdown_on_reconcile(true);
            if stopping {
                super::begin_stop(&mut engine, &mut session, None).unwrap();
            }
            let fills = serde_json::json!({
                "feed": "fills_snapshot",
                "fills": [{
                    "seq": 100, "fill_id": "f1", "order_id": "o1",
                    "instrument": "OTHER_SYMBOL", "buy": true, "qty": "1.000",
                    "price": "100.000", "fee_paid": "1.00", "fee_currency": "USD",
                    "time": 1000
                }]
            });
            session
                .private(&mut engine, &serde_json::to_vec(&fills).unwrap(), 10)
                .unwrap();
            let coverage = crate::reconcile::Coverage {
                started_ns: 10,
                completed_ns: 12,
                private_watermarks: BTreeMap::from([("private/fills".into(), 1)]),
                fills_complete: true,
                cash_complete: true,
                orders_complete: true,
                equivalent_cash: engine.state().ledger.cash_product_atoms,
                equivalent_cash_tolerance: 0,
                position: 0,
                evidence_hashes: vec!["0".repeat(64)],
            };
            let report = session.recover(&mut engine, coverage, &[]).unwrap();
            assert!(report.issues.is_empty(), "{:?}", report.issues);
            assert_eq!(
                engine
                    .state()
                    .halted
                    .contains(mm_core::engine::SHUTDOWN_HALT),
                stopping,
                "stopping={stopping}"
            );
        }
    }
}

#[cfg(test)]
mod evidence_barrier_tests {
    //! Review: no test failed with the core barrier unwired, although a core
    //! fsync started by its own group bound (or by any durable core record in
    //! mid-batch) would otherwise make core records durable ahead of the raw
    //! evidence they reference.
    use super::{EvidenceLog, bind_evidence};
    use mm_core::{
        engine::{Engine, Event},
        journal::{Class, GroupCommit, Journal},
    };
    use std::sync::{Arc, Mutex};

    fn on_disk(path: &std::path::Path) -> usize {
        Journal::read(path, 1 << 22).unwrap().len()
    }

    #[test]
    fn every_core_fsync_first_makes_pending_evidence_durable() {
        let t = tempfile::tempdir().unwrap();
        let v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        let config: mm_core::engine::Config = serde_json::from_value(v["core"].clone()).unwrap();
        let core = t.path().join("core.wal");
        let raw = t.path().join("raw.wal");
        let mut engine = Engine::create(&core, config, 1 << 22).unwrap();
        let mut evidence = Journal::create(&raw, 1 << 22).unwrap();
        let group = GroupCommit {
            maximum_age: std::time::Duration::from_secs(3600),
            ..GroupCommit::default()
        };
        evidence.set_group_commit(group).unwrap();
        let evidence = EvidenceLog(Arc::new(Mutex::new(evidence)));
        bind_evidence(&mut engine, &evidence, Some(group)).unwrap();
        evidence
            .with(|j| j.append_deferred(&"raw public frame", Class::Routine))
            .unwrap();
        assert_eq!(on_disk(&raw), 0, "the frame waits for a group commit");
        let before = on_disk(&core);
        // Any durable core record: its fsync covers the pending evidence.
        engine
            .apply(Event::Trip {
                reason: "operator".into(),
            })
            .unwrap();
        assert_eq!(on_disk(&core), before + 1);
        assert_eq!(on_disk(&raw), 1, "core record durable ahead of evidence");
    }
}

#[cfg(test)]
mod stream_config_tests {
    //! Soak report: the example health TTL (1 s) was shorter than the
    //! ticker period and far shorter than the ping interval, so reference,
    //! trade and book health flapped on a quiet but live connection.
    fn example() -> serde_json::Value {
        serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap()
    }
    fn config(v: serde_json::Value) -> super::ConfigFile {
        serde_json::from_value(v).unwrap()
    }
    fn refused(v: serde_json::Value, needle: &str) {
        let error = config(v).validate().unwrap_err();
        assert!(error.contains(needle), "{error}");
    }

    #[test]
    fn examples_carry_a_health_ttl_longer_than_the_ping_interval() {
        for text in [
            include_str!("../../../archive/kraken/examples/kraken-service.json"),
            include_str!("../../../examples/binance-service.json"),
        ] {
            let config: super::ConfigFile = serde_json::from_str(text).unwrap();
            config.validate().unwrap();
            assert!(config.core.safety_policy.health_ttl_ms > config.ping_interval_ms);
        }
    }

    #[test]
    fn an_expired_fee_schedule_or_misnamed_usage_window_refuses_to_start() {
        let load = || -> super::ConfigFile {
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap()
        };
        load().validate_venue_rules(1_000).unwrap();
        let mut expired = load();
        let fees = expired.binding.contract.fee_schedule.as_mut().unwrap();
        fees.expires_ms = Some(500);
        assert!(expired.validate_venue_rules(1_000).is_err());
        let mut future = load();
        future
            .binding
            .contract
            .fee_schedule
            .as_mut()
            .unwrap()
            .effective_ms = 2_000;
        assert!(future.validate_venue_rules(1_000).is_err());
        let mut window = load();
        window.core.requests.budget.limits.insert(
            "x-mbx-order-count-10s".into(),
            mm_core::request_budget::Limit {
                window_ms: 60_000,
                capacity: 300,
            },
        );
        assert!(window.validate_venue_rules(1_000).is_err());
        window
            .core
            .requests
            .budget
            .limits
            .get_mut("x-mbx-order-count-10s")
            .unwrap()
            .window_ms = 10_000;
        window.validate_venue_rules(1_000).unwrap();
    }

    /// The checked-in service examples spell out every ingress, WAL storage,
    /// run log and alert setting, and the shadow example observes live
    /// public data only: no private stream, execution, model or control.
    #[test]
    fn examples_spell_out_every_setting_and_the_shadow_is_public_only() {
        for text in [
            include_str!("../../../archive/kraken/examples/kraken-service.json"),
            include_str!("../../../examples/binance-service.json"),
            include_str!("../../../archive/kraken/examples/kraken-shadow.json"),
            include_str!("../../../examples/binance-shadow.json"),
        ] {
            let v: serde_json::Value = serde_json::from_str(text).unwrap();
            for key in [
                "queue_capacity",
                "maximum_batch_records",
                "ping_interval_ms",
                "silence_timeout_ms",
                "reconnect_reset_after_ms",
                "wal_group_commit",
                "public_overload",
                "clock_jump",
                "core_wal_segment_bytes",
                "core_wal_checkpoint",
                "evidence_wal_segment_bytes",
                "evidence_wal_retained_segments",
                "archive_retention",
                "archive_compression",
                "runlog",
                "alerts",
            ] {
                assert!(v.get(key).is_some(), "{key} missing");
            }
            let config: super::ConfigFile = serde_json::from_value(v).unwrap();
            config.validate().unwrap();
            assert_eq!(config.queue_capacity, super::DEFAULT_QUEUE_CAPACITY);
        }
        for text in [
            include_str!("../../../archive/kraken/examples/kraken-shadow.json"),
            include_str!("../../../examples/binance-shadow.json"),
        ] {
            let shadow: super::ConfigFile = serde_json::from_str(text).unwrap();
            assert_eq!(shadow.binding.environment, crate::Environment::Live);
            assert!(!shadow.private);
            assert!(shadow.execution.is_none() && shadow.model_release.is_none());
            assert!(shadow.control_socket.is_none());
            assert!(shadow.runlog.is_some());
            let alerts = shadow.alerts.as_ref().unwrap();
            assert!(alerts.command.is_none());
            let caps = &shadow.binding.contract.capabilities;
            assert!(
                !(caps.post_only
                    || caps.cancel
                    || caps.reduce_only_limit
                    || caps.reduce_only_market
                    || caps.amend_loses_priority)
            );
            assert!(shadow.binding.contract.fee_schedule.is_none());
            shadow.validate_venue_rules(1_000).unwrap();
        }
    }

    /// The Binance shadow budgets by the venue's own usage headers, each
    /// dimension with the window its name states.
    #[test]
    fn the_binance_shadow_budgets_by_the_venue_usage_headers() {
        let shadow: super::ConfigFile =
            serde_json::from_str(include_str!("../../../examples/binance-shadow.json")).unwrap();
        assert_eq!(shadow.binding.venue, crate::Venue::Binance);
        let limits = &shadow.core.requests.budget.limits;
        for (name, window) in [
            ("x-mbx-used-weight-1m", 60_000),
            ("x-mbx-order-count-10s", 10_000),
            ("x-mbx-order-count-1m", 60_000),
        ] {
            assert_eq!(limits[name].window_ms, window, "{name}");
            assert_eq!(crate::rest::counter_window_ms(name), Some(window));
        }
        assert!(limits.keys().all(|k| k.starts_with("x-mbx-")));
        for costs in shadow.core.requests.command_costs.values() {
            assert!(costs.keys().all(|k| limits.contains_key(k)));
        }
    }

    #[test]
    fn ping_and_silence_are_service_settings() {
        let mut v = example();
        v["ping_interval_ms"] = 5_000.into();
        v["silence_timeout_ms"] = 12_000.into();
        let config = config(v);
        config.validate().unwrap();
        let tuning = config.stream_tuning();
        assert_eq!(tuning.ping_interval, std::time::Duration::from_secs(5));
        assert_eq!(tuning.silence_timeout, std::time::Duration::from_secs(12));
        // Defaults are the worker's own.
        let default = super::ConfigFile::default_stream_tuning();
        let tuning = self::config(example()).stream_tuning();
        assert_eq!(tuning.ping_interval, default.ping_interval);
        assert_eq!(tuning.silence_timeout, default.silence_timeout);
        // The listen-key keepalive interval is not a service setting: the
        // service always keeps the key alive every 30 minutes.
        assert_eq!(tuning.listen_key_renewal, crate::stream::LISTEN_KEY_RENEWAL);
        assert_eq!(
            tuning.listen_key_renewal,
            std::time::Duration::from_secs(30 * 60)
        );
    }

    #[test]
    fn health_ttl_must_exceed_the_longest_normal_feed_gap() {
        let mut v = example();
        v["core"]["safety_policy"]["health_ttl_ms"] = 1_000.into();
        refused(v, "ping_interval_ms");
        let mut v = example();
        v["core"]["safety_policy"]["health_ttl_ms"] = 15_000.into();
        refused(v, "ping_interval_ms");
        // A fast ping does not excuse a TTL shorter than three ticker periods.
        let mut v = example();
        v["ping_interval_ms"] = 500.into();
        v["silence_timeout_ms"] = 2_000.into();
        v["core"]["safety_policy"]["health_ttl_ms"] = 2_000.into();
        refused(v, "reference");
    }

    #[test]
    fn liveness_bounds_are_checked() {
        let mut v = example();
        v["silence_timeout_ms"] = 15_000.into();
        refused(v, "silence_timeout_ms");
        let mut v = example();
        v["ping_interval_ms"] = 0.into();
        refused(v, "ping_interval_ms");
        // Kraken drops a connection without a ping for a minute.
        let mut v = example();
        v["ping_interval_ms"] = 61_000.into();
        v["silence_timeout_ms"] = 180_000.into();
        v["core"]["safety_policy"]["health_ttl_ms"] = 90_000.into();
        refused(v, "Kraken");
    }

    #[test]
    fn the_reconnect_reset_bound_is_a_positive_service_setting() {
        let mut v = example();
        v["reconnect_reset_after_ms"] = 0.into();
        refused(v, "reconnect_reset_after_ms");
        // The throttle policy must outlast the longest budget window.
        let mut v = example();
        v["core"]["requests"]["budget"]["throttle"]["maximum_ms"] = 60_000.into();
        refused(v, "throttle policy");
        let mut v = example();
        v["reconnect_reset_after_ms"] = 60_000.into();
        let tuning = config(v).stream_tuning();
        assert_eq!(
            tuning.reconnect_reset_after,
            std::time::Duration::from_secs(60)
        );
        let mut v = example();
        v.as_object_mut()
            .unwrap()
            .remove("reconnect_reset_after_ms");
        assert_eq!(
            config(v).stream_tuning().reconnect_reset_after,
            crate::stream::DEFAULT_RECONNECT_RESET_AFTER
        );
        assert_eq!(
            crate::stream::DEFAULT_RECONNECT_RESET_AFTER,
            std::time::Duration::from_millis(300_000)
        );
    }
}

#[cfg(test)]
mod public_restart_tests {
    //! Live soak, PF_LINKUSD: ingress lag above the health TTL was taken for a
    //! failed book and reconnected, and a backlog of an already replaced
    //! connection kept tearing down its successor (PF_XBTUSD: seven
    //! connections in 24 s). Same daemon path as live adapters.
    use crate::stream::{Options, Record};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    const SNAPSHOT: &str = include_str!("../../../archive/kraken/protocol/book_snapshot.json");
    /// A later sequence than the snapshot: applied on it, a gap.
    const GAP: &str = include_str!("../../../archive/kraken/protocol/book.json");

    fn delta(i: u64) -> String {
        serde_json::json!({"feed":"book","product_id":"PF_XBTUSD","side":"buy",
            "seq":326_072_249u64 + i,"price":34892.5,"qty":i,"timestamp":1612269825817u64})
        .to_string()
    }

    type Script = fn(&Options, &mut dyn FnMut(u32, &str, Option<String>, u64)) -> crate::Result<()>;

    #[derive(Debug)]
    struct Scripted(Script);
    impl crate::ExecutionAdapter for Scripted {
        fn key(&self) -> &str {
            "kraken"
        }
        fn run_stream(
            &self,
            options: Options,
            callback: &mut dyn FnMut(Record) -> crate::Result<()>,
        ) -> crate::Result<()> {
            let mut emit = |connection: u32, kind: &str, raw: Option<String>, receive_ns: u64| {
                callback(Record {
                    venue: options.venue,
                    environment: options.environment,
                    symbol: options.symbol.clone(),
                    connection,
                    receive_ns,
                    kind: kind.into(),
                    payload: serde_json::json!({}),
                    raw,
                })
                .unwrap()
            };
            let result = (self.0)(&options, &mut emit);
            if let Err(reason) = &result {
                eprintln!("scripted stream: {reason}");
            }
            result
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

    /// Public-only service (no private, no execution) on the scripted stream.
    fn serve(script: Script) -> crate::Result<super::Report> {
        serve_with(script, |_| {})
    }
    fn serve_with(
        script: Script,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> crate::Result<super::Report> {
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        edit(&mut v);
        let t = tempfile::tempdir().unwrap();
        v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("kraken".into(), Box::new(Scripted(script)));
        super::run_with(config, false, None, None, Arc::new(registry))
    }

    fn now(options: &Options) -> u64 {
        options.base_ns + u64::try_from(options.origin.elapsed().as_nanos()).unwrap()
    }

    fn restart_requested(options: &Options, connection: u32) -> bool {
        options.restart.requested(connection)
    }

    /// Polls until `options` shows a restart of `connection` or `wait` passes.
    fn wait_for_restart(options: &Options, connection: u32, wait: Duration) -> bool {
        let until = Instant::now() + wait;
        while Instant::now() < until {
            if restart_requested(options, connection) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        restart_requested(options, connection)
    }

    /// Public-only service whose WALs are kept for inspection.
    fn serve_in(dir: &std::path::Path, script: Script) -> crate::Result<super::Report> {
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = dir.join("stop").to_str().unwrap().into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("kraken".into(), Box::new(Scripted(script)));
        super::run_with(config, false, None, None, Arc::new(registry))
    }

    fn payloads(path: &std::path::Path) -> Vec<serde_json::Value> {
        mm_core::journal::Journal::read(path, 1 << 22)
            .unwrap()
            .into_iter()
            .map(|r| r.payload)
            .collect()
    }

    static SIGNALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

    /// Audit 2026-11-11 (P5): a SIGTERM/SIGINT ended the process without the
    /// controlled stop. The production entry hands the service the flag its
    /// signal handler sets (`signals`; the handler itself is tested there);
    /// here a test flag stands in for it, set while the stream is still
    /// live. The service then takes the stop-file path: `shutdown_requested`
    /// latched, a clean stop, `Stopped` written last. No venue involved.
    #[test]
    fn a_stop_signal_takes_the_stop_file_path_and_writes_stopped() {
        let t = tempfile::tempdir().unwrap();
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register(
            "kraken".into(),
            Box::new(Scripted(|options, emit| {
                emit(0, "public", Some(SNAPSHOT.into()), now(options));
                SIGNALLED.store(true, std::sync::atomic::Ordering::SeqCst);
                // A live connection: it ends only when the service stops it.
                while !options.stop.load(std::sync::atomic::Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(1));
                }
                Ok(())
            })),
        );
        // On its own thread, so a stop the service ignores fails the test
        // within a bound instead of hanging it.
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = done.send(super::run_stoppable(
                config,
                false,
                None,
                None,
                Arc::new(registry),
                None,
                &super::wall_ns,
                Some(&SIGNALLED),
                super::VenueIo::production(),
            ));
        });
        let report = finished
            .recv_timeout(Duration::from_secs(60))
            .expect("the service ignored the stop flag")
            .unwrap();
        assert!(report.clean_shutdown);
        assert!(
            report
                .halted
                .contains(&mm_core::engine::SHUTDOWN_HALT.to_string())
        );
        assert!(!t.path().join("stop").exists(), "no stop file was used");
        let evidence = payloads(&t.path().join("raw.wal"));
        assert_eq!(
            evidence.last().unwrap().get("Stopped"),
            Some(&serde_json::json!({"clean": true}))
        );
    }

    static STARTUP_STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
    static STARTUP_CONNECTED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);
    static STARTUP_LINKED: std::sync::atomic::AtomicBool =
        std::sync::atomic::AtomicBool::new(false);

    /// Review 7 (C3): a SIGTERM/SIGINT that arrives during startup, before
    /// the service loop, waited for the loop: the driver still made its
    /// startup venue request and the stream workers still connected. Now
    /// every startup step checks the flag: an execution service stopped
    /// during startup builds no venue link, opens no connection, latches
    /// `shutdown_requested` and writes an unclean `Stopped` (the account was
    /// never reconciled). The flag is set before the call; no venue involved.
    #[test]
    fn a_stop_requested_during_startup_opens_nothing_and_writes_an_unclean_stop() {
        use std::sync::atomic::Ordering;
        let t = tempfile::tempdir().unwrap();
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-demo-execution.json"
        ))
        .unwrap();
        v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
        v["execution"]["authority"] = t.path().join("authority").to_str().unwrap().into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register(
            "kraken".into(),
            Box::new(Scripted(|_, _| {
                STARTUP_CONNECTED.store(true, std::sync::atomic::Ordering::SeqCst);
                Ok(())
            })),
        );
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let io = super::VenueIo::injected(|_, _, _| {
                STARTUP_LINKED.store(true, std::sync::atomic::Ordering::SeqCst);
                Err("no venue in this test".into())
            });
            let _ = done.send(super::run_stoppable(
                config,
                false,
                None,
                None,
                Arc::new(registry),
                None,
                &super::wall_ns,
                Some(&STARTUP_STOP),
                io,
            ));
        });
        let report = finished
            .recv_timeout(Duration::from_secs(60))
            .expect("the service ignored the stop flag")
            .unwrap();
        assert!(!STARTUP_LINKED.load(Ordering::SeqCst), "venue link built");
        assert!(
            !STARTUP_CONNECTED.load(Ordering::SeqCst),
            "stream connected"
        );
        assert!(!report.clean_shutdown, "never reconciled: not clean");
        assert!(
            report
                .halted
                .contains(&mm_core::engine::SHUTDOWN_HALT.to_string())
        );
        let evidence = payloads(&t.path().join("raw.wal"));
        assert_eq!(
            evidence.last().unwrap().get("Stopped"),
            Some(&serde_json::json!({"clean": false}))
        );
    }

    /// Group-committed records are all durable once the service stops, in
    /// order, and the raw frame is kept once (not also as parsed JSON).
    #[test]
    fn a_group_committed_stream_is_complete_on_disk_and_stores_raw_once() {
        let t = tempfile::tempdir().unwrap();
        let report = serve_in(t.path(), |options, emit| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            for i in 1..=200 {
                emit(0, "public", Some(delta(i)), now(options));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!((report.records, report.failures), (201, 0));
        let evidence = payloads(&t.path().join("raw.wal"));
        let inputs: Vec<_> = evidence.iter().filter_map(|p| p.get("Input")).collect();
        assert_eq!(inputs.len(), 201);
        for (i, input) in inputs.iter().enumerate() {
            let raw = input["raw"].as_str().unwrap();
            let expected = if i == 0 {
                SNAPSHOT.to_owned()
            } else {
                delta(i as u64)
            };
            assert_eq!(raw, expected);
            assert!(input["payload"].is_null(), "parsed copy of raw stored");
        }
        assert!(evidence.last().unwrap().get("Stopped").is_some());
        let core = payloads(&t.path().join("core.wal"));
        let applied: Vec<_> = core
            .iter()
            .filter_map(|p| p.get("EvidenceApplied"))
            .map(|a| a["frame"]["sequence"].as_u64().unwrap())
            .collect();
        assert_eq!(applied, (1..=201).collect::<Vec<_>>());
    }

    /// Size-segmented WALs: the core keeps every segment (no checkpoint yet),
    /// sealed evidence segments beyond the retained count go to `archive/`,
    /// and the service resumes on both chains.
    #[test]
    fn segmented_wals_rotate_archive_evidence_and_resume() {
        let t = tempfile::tempdir().unwrap();
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
        v["core_wal_segment_bytes"] = (64u64 << 10).into();
        v["evidence_wal_segment_bytes"] = (16u64 << 10).into();
        v["evidence_wal_retained_segments"] = 1.into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        config.validate().unwrap();
        let run = |config: &super::ConfigFile, resume: bool, script: Script| {
            let mut registry = crate::registry::AdapterRegistry::new();
            registry.register("kraken".into(), Box::new(Scripted(script)));
            let config = serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
            super::run_with(config, resume, None, None, Arc::new(registry))
        };
        let report = run(&config, false, |options, emit| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            for i in 1..=600 {
                emit(0, "public", Some(delta(i)), now(options));
            }
            Ok(())
        })
        .unwrap();
        assert_eq!((report.records, report.failures), (601, 0));
        let names = |dir: &std::path::Path, prefix: &str| -> Vec<String> {
            std::fs::read_dir(dir)
                .map(|d| {
                    d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                        .filter(|n| n.starts_with(prefix))
                        .collect()
                })
                .unwrap_or_default()
        };
        assert!(names(t.path(), "core.wal.seg").len() >= 2);
        assert!(names(&t.path().join("archive"), "core.wal").is_empty());
        let archived = names(&t.path().join("archive"), "raw.wal.seg");
        assert!(!archived.is_empty());
        // Head plus at most the retained sealed segment and the active one.
        assert!(names(t.path(), "raw.wal.seg").len() <= 2);
        let applied = mm_core::journal::Journal::read(&t.path().join("core.wal"), 1 << 22)
            .unwrap()
            .iter()
            .filter(|r| r.payload.get("EvidenceApplied").is_some())
            .count();
        assert_eq!(applied, 601);
        let resumed = run(&config, true, |options, emit| {
            emit(1, "public", Some(SNAPSHOT.into()), now(options));
            Ok(())
        })
        .unwrap();
        assert_eq!(resumed.records, 1);
        assert!(resumed.core_sequence > report.core_sequence);
    }

    fn checkpointed(
        dir: &std::path::Path,
        edit: impl FnOnce(&mut serde_json::Value),
    ) -> super::ConfigFile {
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = dir.join("stop").to_str().unwrap().into();
        v["core_wal_segment_bytes"] = (4u64 << 10).into();
        v["core_wal_checkpoint"] = serde_json::json!({"enabled": true, "every_records": 50, "every_bytes": 1u64 << 20, "retained": 2});
        v["archive_retention"] = serde_json::json!({});
        // Small segments mean many fsyncs; a slow test host is not an overload.
        v["public_overload"]["maximum_backlog_ms"] = 600_000.into();
        v["runlog"] = serde_json::json!({ "directory": dir.join("runlog") });
        edit(&mut v);
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        config.validate().unwrap();
        config
    }
    fn run_on(config: &super::ConfigFile, resume: bool, script: Script) -> super::Report {
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("kraken".into(), Box::new(Scripted(script)));
        let config = serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
        super::run_with(config, resume, None, None, Arc::new(registry)).unwrap()
    }
    fn names(dir: &std::path::Path, prefix: &str) -> Vec<String> {
        let mut found: Vec<_> = std::fs::read_dir(dir)
            .map(|d| {
                d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with(prefix))
                    .collect()
            })
            .unwrap_or_default();
        found.sort();
        found
    }
    fn runlog(dir: &std::path::Path) -> Vec<serde_json::Value> {
        names(&dir.join("runlog"), "runlog-")
            .iter()
            .flat_map(|n| {
                std::fs::read_to_string(dir.join("runlog").join(n))
                    .unwrap()
                    .lines()
                    .map(|l| serde_json::from_str(l).unwrap())
                    .collect::<Vec<serde_json::Value>>()
            })
            .collect()
    }
    type Emit<'a> = dyn FnMut(u32, &str, Option<String>, u64) + 'a;
    fn flood(options: &Options, emit: &mut Emit<'_>) -> crate::Result<()> {
        emit(0, "public", Some(SNAPSHOT.into()), now(options));
        for i in 1..=450 {
            emit(0, "public", Some(delta(i)), now(options));
        }
        Ok(())
    }

    /// Production path: the daemon checkpoints and archives the core WAL,
    /// and the state a resume builds from the newest checkpoint and the
    /// retained tail equals a full replay of every record.
    #[test]
    fn daemon_checkpoints_archive_the_core_wal_and_equal_a_full_replay() {
        let t = tempfile::tempdir().unwrap();
        let config = checkpointed(t.path(), |_| {});
        let report = run_on(&config, false, flood);
        assert_eq!((report.records, report.failures), (451, 0));
        let archived = names(&t.path().join("archive"), "core.wal.seg");
        assert!(archived.len() >= 2, "{archived:?}");
        let checkpoints = names(t.path(), "core.wal.ckpt");
        assert_eq!(checkpoints.len(), 2, "{checkpoints:?}");
        let logged: Vec<_> = runlog(t.path())
            .into_iter()
            .filter(|r| r["reason"] == "core_checkpoint")
            .collect();
        assert!(logged.len() >= 3, "{}", logged.len());
        assert_eq!(logged[0]["category"], "wal");
        // The full chain, put back together without checkpoints.
        let full = tempfile::tempdir().unwrap();
        for name in names(t.path(), "core.wal") {
            if !name.contains(".ckpt") {
                std::fs::copy(t.path().join(&name), full.path().join(&name)).unwrap();
            }
        }
        for name in &archived {
            std::fs::copy(t.path().join("archive").join(name), full.path().join(name)).unwrap();
        }
        let replay = mm_core::engine::Engine::resume_report(
            &full.path().join("core.wal"),
            config.maximum_record_bytes,
            mm_core::journal::TailPolicy::Strict,
        )
        .unwrap();
        assert_eq!(replay.origin.checkpoint, None);
        let copy = tempfile::tempdir().unwrap();
        for name in names(t.path(), "core.wal") {
            std::fs::copy(t.path().join(&name), copy.path().join(&name)).unwrap();
        }
        let resumed = mm_core::engine::Engine::resume_report(
            &copy.path().join("core.wal"),
            config.maximum_record_bytes,
            mm_core::journal::TailPolicy::Strict,
        )
        .unwrap();
        assert!(resumed.origin.checkpoint.is_some());
        assert!(resumed.origin.replayed < 100, "{:?}", resumed.origin);
        assert_eq!(
            mm_core::checkpoint::digest(resumed.engine.state()).unwrap(),
            mm_core::checkpoint::digest(replay.engine.state()).unwrap()
        );
        assert_eq!(
            serde_json::to_value(resumed.engine.state()).unwrap(),
            serde_json::to_value(replay.engine.state()).unwrap()
        );
    }

    /// An `archive/` that already holds a segment's name (a WAL rebuilt
    /// beside an old archive) does not stall archiving: the segment is kept
    /// under a suffixed name, logged, and later segments still move.
    #[test]
    fn a_taken_archive_name_is_logged_and_archiving_continues() {
        let t = tempfile::tempdir().unwrap();
        let config = checkpointed(t.path(), |v| {
            v["evidence_wal_segment_bytes"] = (16u64 << 10).into();
            v["evidence_wal_retained_segments"] = 1.into();
        });
        let archive = t.path().join("archive");
        std::fs::create_dir(&archive).unwrap();
        std::fs::write(archive.join("core.wal.seg000001"), b"old chain").unwrap();
        std::fs::write(archive.join("raw.wal.seg000001"), b"old chain").unwrap();
        let report = run_on(&config, false, flood);
        assert_eq!((report.records, report.failures), (451, 0));
        let log = runlog(t.path());
        let conflicts: Vec<_> = log
            .iter()
            .filter(|r| r["reason"] == "archive_name_conflict")
            .collect();
        assert_eq!(conflicts.len(), 2, "{conflicts:?}");
        assert!(
            log.iter().all(|r| r["reason"] != "core_checkpoint_failed"),
            "no checkpoint failed"
        );
        assert_eq!(
            std::fs::read(archive.join("core.wal.seg000001")).unwrap(),
            b"old chain"
        );
        assert!(archive.join("core.wal.seg000001.conflict1").exists());
        assert!(names(&archive, "core.wal.seg000002").len() == 1);
        assert!(archive.join("raw.wal.seg000001.conflict1").exists());
    }

    fn alert_lines(dir: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(dir.join("alerts.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }
    fn core_has(dir: &std::path::Path, tag: &str) -> bool {
        mm_core::journal::Journal::read(&dir.join("core.wal"), 1 << 22)
            .unwrap()
            .iter()
            .any(|r| r.payload.get(tag).is_some())
    }

    /// A restart after a clean stop of a public-only service clears the
    /// stop's `shutdown_requested` halt at once and does not alert it; a
    /// restart after a run that ended without its stop record keeps the
    /// halt and alerts the unclean ending.
    #[test]
    fn a_clean_stop_is_not_an_incident_on_restart_and_an_unclean_one_is() {
        let t = tempfile::tempdir().unwrap();
        let config = checkpointed(t.path(), |v| {
            v["alerts"] = serde_json::json!({"file": t.path().join("alerts.jsonl")});
        });
        // One snapshot, then a live connection until the service stops it
        // at the end of its duration: a stop, not a lost stream.
        let one = |options: &Options, emit: &mut Emit<'_>| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            let until = Instant::now() + Duration::from_secs(10);
            while !options.stop.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        };
        let run_on = |config: &super::ConfigFile, resume: bool, script: Script| {
            let mut registry = crate::registry::AdapterRegistry::new();
            registry.register("kraken".into(), Box::new(Scripted(script)));
            let config = serde_json::from_value(serde_json::to_value(config).unwrap()).unwrap();
            super::run_with(
                config,
                resume,
                Some(Duration::from_millis(200)),
                None,
                Arc::new(registry),
            )
            .unwrap()
        };
        let first = run_on(&config, false, one);
        assert!(first.clean_shutdown);
        assert!(first.halted.iter().any(|h| h == "shutdown_requested"));
        let initial_shutdown_alerts = |alerts: &[serde_json::Value]| {
            alerts
                .iter()
                .filter(|a| a["reason"] == "shutdown_requested" && a["initial"] == true)
                .count()
        };
        let before = alert_lines(t.path()).len();
        run_on(&config, true, one);
        let alerts = alert_lines(t.path());
        assert_eq!(initial_shutdown_alerts(&alerts[before..]), 0, "{alerts:?}");
        assert!(
            alerts[before..]
                .iter()
                .all(|a| a["kind"] != "unclean_restart")
        );
        assert!(core_has(t.path(), "ClearCleanShutdown"));
        let resumed = runlog(t.path())
            .into_iter()
            .find(|r| r["reason"] == "resume_after_clean_stop")
            .expect("clean stop logged");
        assert_eq!(resumed["values"]["cleared"], 1);
        // A run that ends without its stop record: the evidence WAL's last
        // record is not a clean stop.
        {
            let (mut journal, _) = mm_core::journal::Journal::resume_with_policy(
                &t.path().join("raw.wal"),
                config.maximum_record_bytes,
                mm_core::journal::TailPolicy::Strict,
                |_| Ok(()),
            )
            .unwrap();
            journal
                .append(&super::Evidence::Fault {
                    private: false,
                    reason: "killed".into(),
                })
                .unwrap();
        }
        let before = alert_lines(t.path()).len();
        let clears = mm_core::journal::Journal::read(&t.path().join("core.wal"), 1 << 22)
            .unwrap()
            .iter()
            .filter(|r| r.payload.get("ClearCleanShutdown").is_some())
            .count();
        run_on(&config, true, one);
        let alerts = alert_lines(t.path());
        assert_eq!(initial_shutdown_alerts(&alerts[before..]), 1, "{alerts:?}");
        assert!(
            alerts[before..]
                .iter()
                .any(|a| a["kind"] == "unclean_restart"
                    && a["reason"].as_str().unwrap().contains("stays latched")),
            "{alerts:?}"
        );
        let after = mm_core::journal::Journal::read(&t.path().join("core.wal"), 1 << 22)
            .unwrap()
            .iter()
            .filter(|r| r.payload.get("ClearCleanShutdown").is_some())
            .count();
        assert_eq!(after, clears, "an unclean ending clears nothing");
        assert!(
            runlog(t.path())
                .iter()
                .any(|r| r["reason"] == "resume_after_unclean_stop")
        );
        // A stop that could not settle in time is not a clean one either.
        {
            let (mut journal, _) = mm_core::journal::Journal::resume_with_policy(
                &t.path().join("raw.wal"),
                config.maximum_record_bytes,
                mm_core::journal::TailPolicy::Strict,
                |_| Ok(()),
            )
            .unwrap();
            journal
                .append(&super::Evidence::Stopped { clean: false })
                .unwrap();
        }
        let before = alert_lines(t.path()).len();
        run_on(&config, true, one);
        let alerts = alert_lines(t.path());
        assert_eq!(initial_shutdown_alerts(&alerts[before..]), 1, "{alerts:?}");
        assert!(
            alerts[before..]
                .iter()
                .any(|a| a["kind"] == "unclean_restart"
                    && a["reason"].as_str().unwrap().contains("without settling")),
            "{alerts:?}"
        );
        let last = mm_core::journal::Journal::read(&t.path().join("core.wal"), 1 << 22)
            .unwrap()
            .iter()
            .filter(|r| r.payload.get("ClearCleanShutdown").is_some())
            .count();
        assert_eq!(last, clears);
    }

    /// The host can sleep while a turn drains its batch: the jump is then
    /// seen again right before the model and driver tick, which must not
    /// run on the stale book; the jump is handled at the next turn's start.
    #[test]
    fn a_jump_seen_before_the_tick_skips_it_and_is_handled_next_turn() {
        let config = super::ClockJumpConfig {
            maximum_skew_ms: 2_000,
            maximum_loop_gap_ms: 10_000,
        };
        let mut watch = super::ClockWatch::new(config);
        let ms = 1_000_000u64;
        let wall0 = 1_700_000_000_000 * ms;
        assert_eq!(watch.turn(0, wall0), None);
        assert!(watch.before_tick(ms, wall0 + ms));
        assert_eq!(watch.turn(2 * ms, wall0 + 2 * ms), None);
        // The host sleeps an hour during the drain.
        assert!(!watch.before_tick(3 * ms, wall0 + 3_600_000 * ms));
        let jump = watch.turn(4 * ms, wall0 + 3_600_001 * ms).unwrap();
        assert_eq!(jump.mono_gap_ns, ms);
        assert_eq!(watch.turn(5 * ms, wall0 + 3_600_002 * ms), None);
        assert!(watch.before_tick(6 * ms, wall0 + 3_600_003 * ms));
    }

    #[test]
    fn the_clock_watch_flags_skew_and_long_turns_only() {
        let config = super::ClockJumpConfig {
            maximum_skew_ms: 2_000,
            maximum_loop_gap_ms: 10_000,
        };
        let mut watch = super::ClockWatch::new(config);
        let ms = 1_000_000u64;
        let wall0 = 1_700_000_000_000 * ms;
        assert_eq!(watch.sample(0, wall0), None, "first sample");
        assert_eq!(watch.sample(5 * ms, wall0 + 5 * ms), None);
        // Ordinary jitter and a slow turn below both bounds.
        assert_eq!(watch.sample(1_505 * ms, wall0 + 3_000 * ms), None);
        // Host slept an hour: monotonic +1 ms, wall +1 h.
        let jump = watch
            .sample(1_506 * ms, wall0 + 3_000 * ms + 3_600_000 * ms)
            .unwrap();
        assert_eq!(jump.mono_gap_ns, ms);
        assert_eq!(jump.wall_gap_ns, 3_600_000 * ms as i64);
        // Wall clock stepped back.
        assert!(watch.sample(1_507 * ms, wall0).is_some());
        // A stalled turn: both clocks agree, but 11 s passed.
        assert!(watch.sample(12_507 * ms, wall0 + 11_000 * ms).is_some());
        assert_eq!(watch.sample(12_508 * ms, wall0 + 11_001 * ms), None);
    }

    static WALL_OFFSET_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    /// The fee schedule is checked against the wall clock every turn: when it
    /// expires mid-run the service latches it once (the session holds new
    /// quotes and withdraws resting ones), logs and alerts it. A restart
    /// with the expired schedule refuses to start.
    #[test]
    fn a_fee_schedule_expiring_mid_run_is_latched_logged_and_alerted() {
        use std::sync::atomic::Ordering;
        let t = tempfile::tempdir().unwrap();
        let wall_ms = super::wall_ns() / 1_000_000;
        let expires = wall_ms + 3_600_000;
        let schedule = serde_json::json!({
            "venue": "kraken", "instrument": "PF_XBTUSD", "account": "synthetic",
            "source": "synthetic test schedule", "version": 3,
            "effective_ms": 1, "expires_ms": expires,
            "maker_fee_millibp": 0, "taker_fee_millibp": 5000,
            "fee_currency": "USD", "eligible": true, "rounding_scale": 8
        });
        let config = checkpointed(t.path(), |v| {
            v["alerts"] = serde_json::json!({"file": t.path().join("alerts.jsonl")});
            v["core_wal_checkpoint"]["enabled"] = false.into();
            v["binding"]["contract"]["fee_schedule"] = schedule.clone();
            v["core"]["contract"]["fee_schedule"] = schedule.clone();
        });
        static FEE_WALL_OFFSET_NS: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let script: Script = |options, emit| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            std::thread::sleep(Duration::from_millis(100));
            // The wall clock passes the expiry (two hours on).
            FEE_WALL_OFFSET_NS.store(7_200 * 1_000_000_000, Ordering::Relaxed);
            let until = Instant::now() + Duration::from_secs(10);
            while !options.stop.load(Ordering::Relaxed) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        };
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("kraken".into(), Box::new(Scripted(script)));
        let wall = || super::wall_ns() + FEE_WALL_OFFSET_NS.load(Ordering::Relaxed);
        super::run_with_clock(
            serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap(),
            false,
            Some(Duration::from_millis(600)),
            None,
            Arc::new(registry),
            None,
            &wall,
        )
        .unwrap();
        let log = runlog(t.path());
        let expired: Vec<_> = log
            .iter()
            .filter(|r| r["reason"] == "fee_schedule_expired")
            .collect();
        assert_eq!(expired.len(), 1, "latched once");
        assert!(
            expired[0]["detail"]
                .as_str()
                .unwrap()
                .contains("fee schedule version 3 expired at"),
            "{}",
            expired[0]
        );
        assert_eq!(expired[0]["values"]["expires_ms"], expires);
        let alerts = alert_lines(t.path());
        assert_eq!(
            alerts
                .iter()
                .filter(|a| a["kind"] == "fee_schedule_expired")
                .count(),
            1
        );
        // Before the expiry nothing lapsed; at and after it, it has.
        assert!(super::fee_schedule_lapse(&config.binding, expires - 1).is_none());
        assert!(super::fee_schedule_lapse(&config.binding, expires).is_some());
        // Not yet effective (the wall clock stepped back) lapses too.
        assert!(super::fee_schedule_lapse(&config.binding, 0).is_some());
        // A restart refuses the expired schedule.
        let mut later = serde_json::to_value(&config).unwrap();
        later["binding"]["contract"]["fee_schedule"]["expires_ms"] = (wall_ms - 1).into();
        later["core"]["contract"]["fee_schedule"]["expires_ms"] = (wall_ms - 1).into();
        let later: super::ConfigFile = serde_json::from_value(later).unwrap();
        assert!(later.validate().unwrap_err().contains("fee schedule"));
    }

    /// Review: the clock check right before the model and driver tick had
    /// no daemon-level test. The injected wall clock jumps two hours, past
    /// the fee schedule's expiry, at its K-th reading, whichever check
    /// takes that reading: the turn's start, or the one before the tick. In
    /// every case the jump is handled (`clock_jump`) before anything in the
    /// tick acts on the new wall time (`fee_schedule_expired`). Without the
    /// check before the tick, the reading that sees the jump first would be
    /// the tick's, and the expiry would come first.
    #[test]
    fn nothing_in_the_tick_acts_on_a_wall_reading_before_its_jump_is_handled() {
        let wall_ms = super::wall_ns() / 1_000_000;
        let schedule = serde_json::json!({
            "venue": "kraken", "instrument": "PF_XBTUSD", "account": "synthetic",
            "source": "synthetic test schedule", "version": 3,
            "effective_ms": 1, "expires_ms": wall_ms + 3_600_000,
            "maker_fee_millibp": 0, "taker_fee_millibp": 5000,
            "fee_currency": "USD", "eligible": true, "rounding_scale": 8
        });
        let script: Script = |options, emit| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            let until = Instant::now() + Duration::from_secs(10);
            while !options.stop.load(std::sync::atomic::Ordering::Relaxed) && Instant::now() < until
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        };
        // Reading 1 is the first turn's, the first sample: nothing to
        // compare it with. From reading 2 on every check site is reached.
        for k in 2..=9u64 {
            let t = tempfile::tempdir().unwrap();
            let config = checkpointed(t.path(), |v| {
                v["core_wal_checkpoint"]["enabled"] = false.into();
                v["binding"]["contract"]["fee_schedule"] = schedule.clone();
                v["core"]["contract"]["fee_schedule"] = schedule.clone();
            });
            let mut registry = crate::registry::AdapterRegistry::new();
            registry.register("kraken".into(), Box::new(Scripted(script)));
            let readings = std::cell::Cell::new(0u64);
            let wall = || {
                readings.set(readings.get() + 1);
                super::wall_ns()
                    + if readings.get() >= k {
                        7_200 * 1_000_000_000
                    } else {
                        0
                    }
            };
            let report = super::run_with_clock(
                serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap(),
                false,
                // Long enough for the K-th reading on a loaded test host:
                // the stop starts when the duration has passed.
                Some(Duration::from_millis(1_000)),
                None,
                Arc::new(registry),
                None,
                &wall,
            )
            .unwrap();
            assert!(readings.get() > k, "k={k}: {} readings", readings.get());
            assert_eq!(report.clock_jumps, 1, "k={k}");
            let reasons: Vec<String> = runlog(t.path())
                .iter()
                .map(|r| r["reason"].as_str().unwrap().to_owned())
                .collect();
            let at = |reason: &str| reasons.iter().position(|r| r == reason);
            let jump = at("clock_jump").unwrap_or_else(|| panic!("k={k}: {reasons:?}"));
            let expiry = at("fee_schedule_expired").unwrap_or_else(|| panic!("k={k}: {reasons:?}"));
            assert!(jump < expiry, "k={k}: {reasons:?}");
        }
    }

    /// Review: no daemon-level test failed with the core archive pruned
    /// past `Engine::prune_archive` (straight through the journal). The
    /// first checkpoint is damaged on disk once written; at the next one,
    /// which archives segments, only one of the two retained checkpoints is
    /// valid, so the engine keeps the archive (and says so) until two valid
    /// checkpoints cover it again.
    #[test]
    fn the_daemon_prunes_the_core_archive_only_through_the_engine_guard() {
        static DIR: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
        let t = tempfile::tempdir().unwrap();
        *DIR.lock().unwrap() = Some(t.path().to_path_buf());
        let config = checkpointed(t.path(), |v| {
            v["archive_retention"] = serde_json::json!({"maximum_segments": 0});
        });
        let report = run_on(&config, false, |options, emit| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            // Up to the first checkpoint (record 51) and not to the second.
            for i in 1..=60 {
                emit(0, "public", Some(delta(i)), now(options));
            }
            let dir = DIR.lock().unwrap().clone().unwrap();
            let until = Instant::now() + Duration::from_secs(10);
            let first = loop {
                if let Some(name) = names(&dir, "core.wal.ckpt")
                    .into_iter()
                    .find(|n| !n.contains("tmp"))
                {
                    break name;
                }
                assert!(Instant::now() < until, "no checkpoint written");
                std::thread::sleep(Duration::from_millis(1));
            };
            std::fs::write(dir.join(first), b"BMMCKP01 damaged").unwrap();
            for i in 61..=200 {
                emit(0, "public", Some(delta(i)), now(options));
            }
            Ok(())
        });
        assert_eq!((report.records, report.failures), (201, 0));
        let core: Vec<_> = runlog(t.path())
            .into_iter()
            .filter(|r| {
                matches!(
                    r["reason"].as_str(),
                    Some("archive_prune_withheld" | "archive_pruned")
                ) && r["detail"].as_str().unwrap().starts_with("core.wal")
            })
            .collect();
        assert_eq!(core[0]["reason"], "archive_prune_withheld", "{core:?}");
        assert!(
            core[0]["detail"]
                .as_str()
                .unwrap()
                .contains("1 of 2 retained checkpoints"),
            "{}",
            core[0]
        );
        // Pruned once two valid checkpoints cover the archive again.
        assert!(core.iter().any(|r| r["reason"] == "archive_pruned"));
    }

    /// A host sleep seen through an injected wall clock: the backlog the
    /// old connection still delivers is dropped unjournaled, the book is
    /// invalid and resubscribed, the deadman and health are dropped in the
    /// kernel, and it is logged and alerted but never counted as overload.
    #[test]
    fn a_clock_jump_drops_the_backlog_and_resubscribes_without_an_overload() {
        use std::sync::atomic::Ordering;
        let t = tempfile::tempdir().unwrap();
        let config = checkpointed(t.path(), |v| {
            v["alerts"] = serde_json::json!({"file": t.path().join("alerts.jsonl")});
            v["core_wal_checkpoint"]["enabled"] = false.into();
        });
        let script: Script = |options, emit| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            for i in 1..=5 {
                emit(0, "public", Some(delta(i)), now(options));
            }
            std::thread::sleep(Duration::from_millis(50));
            // The host sleeps: the wall clock moves an hour, monotonic not.
            WALL_OFFSET_NS.store(3_600 * 1_000_000_000, Ordering::Relaxed);
            assert!(wait_for_restart(options, 0, Duration::from_secs(10)));
            // What the socket buffered across the sleep arrives now.
            for i in 6..=40 {
                emit(0, "public", Some(delta(i)), now(options));
            }
            emit(1, "public", Some(SNAPSHOT.into()), now(options));
            let until = Instant::now() + Duration::from_secs(10);
            while !options.stop.load(Ordering::Relaxed) && Instant::now() < until {
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        };
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("kraken".into(), Box::new(Scripted(script)));
        let wall = || super::wall_ns() + WALL_OFFSET_NS.load(Ordering::Relaxed);
        let report = super::run_with_clock(
            serde_json::from_value(serde_json::to_value(&config).unwrap()).unwrap(),
            false,
            Some(Duration::from_millis(600)),
            None,
            Arc::new(registry),
            None,
            &wall,
        )
        .unwrap();
        assert_eq!(report.clock_jumps, 1);
        assert_eq!(report.shed_records, 35, "the stale backlog is dropped");
        assert_eq!(report.records, 7, "6 before the jump, 1 fresh snapshot");
        assert!(
            !report
                .halted
                .iter()
                .any(|h| h == super::PUBLIC_OVERLOAD_HALT)
        );
        let rows = mm_core::journal::Journal::read(&t.path().join("core.wal"), 1 << 22).unwrap();
        assert!(
            rows.iter()
                .any(|r| r.payload.get("ClockDiscontinuity").is_some())
        );
        assert!(
            rows.iter()
                .any(|r| r.payload["BookInvalid"]["reason"] == super::CLOCK_JUMP)
        );
        let log = runlog(t.path());
        assert_eq!(
            log.iter().filter(|r| r["reason"] == "clock_jump").count(),
            1
        );
        assert!(
            log.iter()
                .all(|r| r["reason"] != "reconnect_ingress_overload")
        );
        let alerts = alert_lines(t.path());
        assert_eq!(
            alerts.iter().filter(|a| a["kind"] == "clock_jump").count(),
            1
        );
        assert!(alerts.iter().all(|a| a["kind"] != "overload"));
    }

    /// The optional compression hook runs its local command on every newly
    /// archived segment, logs the outcome, and retention counts the
    /// compressed files; a failing command leaves the segment as archived.
    #[test]
    fn archived_segments_go_through_the_compression_hook() {
        let gzip = "/usr/bin/gzip";
        if !std::path::Path::new(gzip).exists() {
            eprintln!("skipped: {gzip} not present");
            return;
        }
        let t = tempfile::tempdir().unwrap();
        let config = checkpointed(t.path(), |v| {
            v["evidence_wal_segment_bytes"] = (16u64 << 10).into();
            v["evidence_wal_retained_segments"] = 1.into();
            v["archive_compression"] =
                serde_json::json!({"command": [gzip, "-f"], "timeout_ms": 10_000});
        });
        let report = run_on(&config, false, flood);
        assert_eq!((report.records, report.failures), (451, 0));
        let archive = t.path().join("archive");
        let log = runlog(t.path());
        let compressed = log
            .iter()
            .filter(|r| r["reason"] == "archive_compressed")
            .count();
        assert!(compressed >= 3, "{compressed}");
        assert!(log.iter().all(|r| r["reason"] != "archive_compress_failed"));
        // Jobs still queued at the stop are skipped and stay uncompressed.
        let gz = names(&archive, "")
            .iter()
            .filter(|n| n.ends_with(".gz"))
            .count();
        assert_eq!(gz, compressed);
        // A segment needed for a full replay is reported as compressed.
        let gap = mm_core::journal::gap(&t.path().join("core.wal"))
            .unwrap()
            .unwrap();
        assert!(!gap.transformed.is_empty(), "{gap:?}");
        assert!(gap.missing().is_empty());
        // A failing command: logged, the segment stays as archived.
        let t = tempfile::tempdir().unwrap();
        let config = checkpointed(t.path(), |v| {
            v["archive_compression"] = serde_json::json!({"command": ["/usr/bin/false"]});
        });
        run_on(&config, false, flood);
        let log = runlog(t.path());
        assert!(log.iter().any(|r| r["reason"] == "archive_compress_failed"));
        assert!(!names(&t.path().join("archive"), "core.wal.seg").is_empty());
        assert!(
            names(&t.path().join("archive"), "core.wal.seg")
                .iter()
                .all(|n| !n.ends_with(".gz"))
        );
        // A relative program is refused at startup.
        let mut v = serde_json::to_value(&config).unwrap();
        v["archive_compression"] = serde_json::json!({"command": ["gzip"]});
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        assert!(config.validate().unwrap_err().contains("absolute"));
    }

    /// Archive retention deletes the oldest archived segments, logs each,
    /// and the service resumes from its checkpoint afterwards.
    #[test]
    fn archive_retention_prunes_with_a_log_and_the_service_resumes() {
        let t = tempfile::tempdir().unwrap();
        let config = checkpointed(t.path(), |v| {
            v["evidence_wal_segment_bytes"] = (16u64 << 10).into();
            v["evidence_wal_retained_segments"] = 1.into();
            v["archive_retention"] = serde_json::json!({"maximum_segments": 2});
        });
        let report = run_on(&config, false, flood);
        let faults: Vec<_> = payloads(&t.path().join("raw.wal"))
            .into_iter()
            .filter(|p| p.get("Fault").is_some())
            .collect();
        assert_eq!((report.records, report.failures), (451, 0), "{faults:?}");
        assert_eq!(names(&t.path().join("archive"), "core.wal.seg").len(), 2);
        assert_eq!(names(&t.path().join("archive"), "raw.wal.seg").len(), 2);
        let log = runlog(t.path());
        let pruned: Vec<_> = log
            .iter()
            .filter(|r| r["reason"] == "archive_pruned")
            .collect();
        assert!(
            pruned.iter().any(|r| r["detail"] == "core.wal"),
            "{pruned:?}"
        );
        assert!(
            pruned.iter().any(|r| r["detail"] == "raw.wal"),
            "{pruned:?}"
        );
        assert!(
            pruned
                .iter()
                .all(|r| r["values"]["bytes"].as_u64().unwrap() > 0)
        );
        let resumed = run_on(&config, true, |options, emit| {
            emit(1, "public", Some(SNAPSHOT.into()), now(options));
            Ok(())
        });
        assert_eq!((resumed.records, resumed.failures), (1, 0));
        assert!(resumed.core_sequence > report.core_sequence);
        let origin = runlog(t.path())
            .into_iter()
            .find(|r| r["reason"] == "resume_checkpoint")
            .expect("resume origin logged");
        assert!(
            origin["values"]["checkpoint"].as_u64().is_some(),
            "{origin}"
        );
        assert_eq!(origin["values"]["rejected"], 0);
    }

    #[test]
    fn checkpoints_must_keep_the_core_wal_below_its_soft_watermark() {
        let t = tempfile::tempdir().unwrap();
        let mut v = serde_json::to_value(checkpointed(t.path(), |_| {})).unwrap();
        v["maximum_core_wal_bytes"] = (1u64 << 30).into();
        v["core_wal_segment_bytes"] = (64u64 << 20).into();
        v["core_wal_checkpoint"]["every_bytes"] = (512u64 << 20).into();
        let config: super::ConfigFile = serde_json::from_value(v.clone()).unwrap();
        let refused = config.validate().unwrap_err();
        assert!(refused.contains("soft watermark"), "{refused}");
        v["core_wal_checkpoint"]["every_bytes"] = (64u64 << 20).into();
        let config: super::ConfigFile = serde_json::from_value(v.clone()).unwrap();
        config.validate().unwrap();
        v["core_wal_checkpoint"]["retained"] = 0.into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        assert!(config.validate().is_err());
    }

    /// Appending alert lines to a WAL file corrupts it under the running
    /// writer, so no spelling of a WAL, its segments, checkpoints or archive
    /// may be the alert file.
    #[test]
    fn the_alert_file_cannot_alias_a_wal_or_its_companions() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path();
        let base = serde_json::to_value(checkpointed(dir, |_| {})).unwrap();
        let with = |file: std::path::PathBuf| {
            let mut v = base.clone();
            v["alerts"] = serde_json::json!({ "file": file });
            serde_json::from_value::<super::ConfigFile>(v)
                .unwrap()
                .validate()
        };
        for alias in [
            dir.join(".").join("core.wal"),
            dir.join("runlog").join("..").join("raw.wal"),
            dir.join("core.wal.seg000001"),
            dir.join("core.wal.ckpt00000000000000000007"),
            dir.join("archive").join("raw.wal.seg000003"),
            dir.join("x").join("..").join("stop"),
        ] {
            let refused = with(alias.clone()).err();
            assert!(
                refused.as_deref().is_some_and(|r| r.contains("alert file")),
                "{alias:?}: {refused:?}"
            );
        }
        with(dir.join("alerts.jsonl")).unwrap();
        with(dir.join("core.alerts.jsonl")).unwrap();
        // An existing WAL reached through a symlink or a hard link.
        std::fs::write(dir.join("core.wal"), b"BMMWAL02").unwrap();
        std::os::unix::fs::symlink(dir.join("core.wal"), dir.join("linked.jsonl")).unwrap();
        std::fs::hard_link(dir.join("core.wal"), dir.join("hard.jsonl")).unwrap();
        for alias in ["linked.jsonl", "hard.jsonl"] {
            let refused = with(dir.join(alias)).err();
            assert!(
                refused.as_deref().is_some_and(|r| r.contains("alert file")),
                "{alias}: {refused:?}"
            );
        }
        with(dir.join("alerts.jsonl")).unwrap();
    }

    #[test]
    fn ingress_lag_alone_does_not_restart_the_public_connection() {
        let report = serve_with(
            |options, emit| {
                // The configured liveness bounds reach the worker.
                if options.tuning.ping_interval != Duration::from_secs(1)
                    || options.tuning.silence_timeout != Duration::from_secs(3)
                {
                    return Err("service stream tuning not passed to the worker".into());
                }
                emit(0, "public", Some(SNAPSHOT.into()), options.base_ns + 1);
                // The service reads these well after the 3 s health TTL: a
                // processing backlog, while the connection itself is fine.
                std::thread::sleep(Duration::from_millis(3300));
                for i in 1..=5 {
                    emit(0, "public", Some(delta(i)), options.base_ns + 1 + i);
                }
                if wait_for_restart(options, 0, Duration::from_secs(1)) {
                    return Err("lagging records restarted a healthy connection".into());
                }
                Ok(())
            },
            |v| {
                // The shortest TTL validation allows, and a public backlog
                // bound beyond the lag.
                v["core"]["safety_policy"]["health_ttl_ms"] = 3000.into();
                v["ping_interval_ms"] = 1000.into();
                v["silence_timeout_ms"] = 3000.into();
            },
        )
        .unwrap();
        assert_eq!((report.records, report.failures), (6, 0));
    }

    /// Live soak 2, PF_XBTUSD: once the core WAL reached its safety reserve,
    /// every public record was refused, the book broke on the missing deltas
    /// and the service resubscribed every ~3 s (connections 2 to 5 in 10 s)
    /// while each fresh snapshot was refused again, filling the evidence WAL
    /// with records the core could never use. Policy: public observation stops
    /// for good once a routine record could be refused; the book stays
    /// invalid, no resubscription, and the evidence budget is kept for
    /// private and safety records.
    #[test]
    fn a_core_wal_at_its_reserve_stops_public_observation_without_resubscribing() {
        let t = tempfile::tempdir().unwrap();
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
        v["maximum_record_bytes"] = (16u64 << 10).into();
        v["maximum_core_wal_bytes"] = (400u64 << 10).into();
        // The budget must fill: no checkpoint retires core segments here.
        v["core_wal_checkpoint"]["enabled"] = false.into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register(
            "kraken".into(),
            Box::new(Scripted(|options, emit| {
                emit(0, "public", Some(SNAPSHOT.into()), now(options));
                for i in 1..=2000 {
                    emit(0, "public", Some(delta(i)), now(options));
                }
                if wait_for_restart(options, 0, Duration::from_secs(1)) {
                    return Err("a full core WAL led to a resubscription".into());
                }
                // A fresh connection (the worker's own reconnect) is not
                // observed either.
                emit(0, "disconnect", None, now(options));
                emit(1, "public", Some(SNAPSHOT.into()), now(options));
                if wait_for_restart(options, 1, Duration::from_millis(300)) {
                    return Err("a full core WAL led to a resubscription".into());
                }
                Ok(())
            })),
        );
        let report = super::run_with(config, false, None, None, Arc::new(registry)).unwrap();
        assert!(report.halted.contains(&super::WAL_BUDGET_HALT.to_string()));
        // No record was refused by the core, so none failed.
        assert_eq!(report.failures, 0, "{:?}", report.halted);
        assert!(report.shed_records > 0);
        assert_eq!(report.records + report.shed_records, 2003);
        let evidence = payloads(&t.path().join("raw.wal"));
        let inputs = evidence.iter().filter(|p| p.get("Input").is_some()).count() as u64;
        assert_eq!(inputs, report.records, "dropped records were journaled");
        assert!(evidence.iter().any(|p| p.get("Fault").is_some_and(|f| {
            f["reason"]
                .as_str()
                .unwrap()
                .contains(super::PUBLIC_WAL_RESERVE)
        })));
        let core = mm_core::journal::Journal::read(&t.path().join("core.wal"), 1 << 22).unwrap();
        let applied = core
            .iter()
            .filter(|r| r.payload.get("EvidenceApplied").is_some())
            .count() as u64;
        assert_eq!(applied, report.records);
        let invalid: Vec<_> = core
            .iter()
            .filter_map(|r| r.payload.get("BookInvalid"))
            .map(|b| b["reason"].as_str().unwrap().to_owned())
            .collect();
        assert!(
            invalid.iter().any(|r| r == super::PUBLIC_WAL_RESERVE),
            "{invalid:?}"
        );
    }

    #[test]
    fn backlog_of_a_replaced_connection_cannot_restart_its_successor() {
        let report = serve(|options, emit| {
            emit(0, "public", Some(SNAPSHOT.into()), now(options));
            emit(0, "public", Some(GAP.into()), now(options));
            if !wait_for_restart(options, 0, Duration::from_secs(5)) {
                return Err("an invalid book did not restart its connection".into());
            }
            // The worker has honoured the request and connected again; the
            // replaced connection's backlog is still queued in front of the
            // new connection's first record.
            for i in 1..=5 {
                emit(0, "public", Some(delta(i)), now(options));
            }
            emit(0, "disconnect", None, now(options));
            emit(1, "public", Some(SNAPSHOT.into()), now(options));
            if wait_for_restart(options, 1, Duration::from_secs(1)) {
                return Err("the replaced connection's backlog restarted its successor".into());
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(report.records, 9);
    }
}

#[cfg(test)]
mod overload_tests {
    //! Soak report, PF_XBTUSD: the ingress queue filled after 90 s and the
    //! service stopped with "reconnect required" while its own disconnect
    //! record could not be queued either. Policy: a public overload drops
    //! that connection's backlog, invalidates the book and subscribes afresh;
    //! more than `maximum` overloads within `window_ms` stop the service; a
    //! private overload stops it at once. Same daemon path as live adapters.
    use crate::stream::{Options, Record};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    const SNAPSHOT: &str = include_str!("../../../archive/kraken/protocol/book_snapshot.json");

    fn delta(i: u64) -> String {
        serde_json::json!({"feed":"book","product_id":"PF_XBTUSD","side":"buy",
            "seq":326_072_249u64 + i,"price":34892.5,"qty":i,"timestamp":1612269825817u64})
        .to_string()
    }

    /// Emits (connection, kind, raw, receive_ns) and sees the service's answer.
    type Emit<'a> = dyn FnMut(u32, &str, Option<String>, u64) -> crate::Result<()> + 'a;
    type Script = fn(&Options, &mut Emit<'_>) -> crate::Result<()>;

    #[derive(Debug)]
    struct Flooding(Script);
    impl crate::ExecutionAdapter for Flooding {
        fn key(&self) -> &str {
            "kraken"
        }
        fn run_stream(
            &self,
            options: Options,
            callback: &mut dyn FnMut(Record) -> crate::Result<()>,
        ) -> crate::Result<()> {
            let mut emit = |connection: u32, kind: &str, raw: Option<String>, receive_ns: u64| {
                callback(Record {
                    venue: options.venue,
                    environment: options.environment,
                    symbol: options.symbol.clone(),
                    connection,
                    receive_ns,
                    kind: kind.into(),
                    payload: serde_json::json!({}),
                    raw,
                })
            };
            (self.0)(&options, &mut emit)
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

    fn now(options: &Options) -> u64 {
        options.base_ns + u64::try_from(options.origin.elapsed().as_nanos()).unwrap()
    }

    /// Floods `connection` until the service refuses a record.
    fn flood(options: &Options, emit: &mut Emit<'_>, connection: u32) -> crate::Result<()> {
        emit(connection, "public", Some(SNAPSHOT.into()), now(options))?;
        for i in 1..=1_000_000 {
            if emit(connection, "public", Some(delta(i)), now(options)).is_err() {
                // As the stream worker: the session ends and its disconnect
                // record follows. The service must not fail on it.
                return emit(connection, "disconnect", None, now(options));
            }
        }
        Err("the service kept up with the flood".into())
    }

    /// Waits for the service to shed `connection` (it asks for a restart).
    fn shed(options: &Options, connection: u32) -> crate::Result<()> {
        let until = Instant::now() + Duration::from_secs(10);
        while !options.restart.requested(connection) {
            if Instant::now() > until {
                return Err("overloaded connection never shed".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        // The worker's reconnect delay.
        std::thread::sleep(Duration::from_millis(300));
        Ok(())
    }

    struct Run {
        dir: tempfile::TempDir,
        report: crate::Result<super::Report>,
    }
    impl Run {
        fn payloads(&self, name: &str) -> Vec<serde_json::Value> {
            mm_core::journal::Journal::read(&self.dir.path().join(name), 1 << 23)
                .unwrap()
                .into_iter()
                .map(|r| r.payload)
                .collect()
        }
        fn faults(&self) -> Vec<String> {
            self.payloads("raw.wal")
                .iter()
                .filter_map(|p| p.get("Fault"))
                .map(|f| f["reason"].as_str().unwrap().to_owned())
                .collect()
        }
        fn core_has(&self, kind: &str, reason: &str) -> bool {
            self.payloads("core.wal")
                .iter()
                .filter_map(|p| p.get(kind))
                .any(|e| e["reason"] == reason)
        }
    }

    fn serve(script: Script, edit: impl FnOnce(&mut serde_json::Value)) -> Run {
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        v["core_wal"] = dir.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = dir.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = dir.path().join("stop").to_str().unwrap().into();
        // A small queue and one fsync per record: the flood outruns it.
        v["queue_capacity"] = 8.into();
        v["wal_group_commit"] =
            serde_json::json!({"enabled": false, "maximum_records": 1, "maximum_age_ms": 1});
        edit(&mut v);
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("kraken".into(), Box::new(Flooding(script)));
        let report = super::run_with(config, false, None, None, Arc::new(registry));
        Run { dir, report }
    }

    /// `serve` whose fatal stops call `exit` in place of the driver.
    fn serve_exit(
        script: Script,
        edit: impl FnOnce(&mut serde_json::Value),
        exit: Box<dyn super::StopExit>,
        dir: tempfile::TempDir,
    ) -> Run {
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        v["core_wal"] = dir.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = dir.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = dir.path().join("stop").to_str().unwrap().into();
        v["queue_capacity"] = 8.into();
        v["wal_group_commit"] =
            serde_json::json!({"enabled": false, "maximum_records": 1, "maximum_age_ms": 1});
        v["runlog"] = serde_json::json!({ "directory": dir.path().join("runlog") });
        edit(&mut v);
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("kraken".into(), Box::new(Flooding(script)));
        let report =
            super::run_with_exit(config, false, None, None, Arc::new(registry), Some(exit));
        Run { dir, report }
    }

    #[test]
    fn public_overload_drops_the_backlog_and_subscribes_afresh() {
        let run = serve(
            |options, emit| {
                flood(options, emit, 0)?;
                shed(options, 0)?;
                // The successor's snapshot and data are taken again.
                emit(1, "public", Some(SNAPSHOT.into()), now(options))?;
                for i in 1..=3 {
                    emit(1, "public", Some(delta(i)), now(options))?;
                }
                Ok(())
            },
            |_| {},
        );
        let report = run.report.as_ref().unwrap();
        assert!(report.failures >= 1);
        assert!(report.shed_records > 0);
        assert!(
            !report
                .halted
                .contains(&"public_ingress_overload".to_owned()),
            "{:?}",
            report.halted
        );
        assert!(run.core_has("BookInvalid", "public_ingress_overload"));
        assert!(
            run.faults().iter().any(|f| f.contains("overload")),
            "{:?}",
            run.faults()
        );
        // The successor's records were journaled and applied.
        let inputs: Vec<_> = run
            .payloads("raw.wal")
            .into_iter()
            .filter_map(|p| p.get("Input").cloned())
            .collect();
        assert_eq!(
            inputs
                .iter()
                .filter(|i| i["connection"] == 1 && i["kind"] == "public")
                .count(),
            4
        );
    }

    /// Soak 2: `reconnect_ingress_overload.dropped` was the count dropped
    /// before the event (0 at the first overload, 4096 at the second). Each
    /// event now carries the backlog it dropped and the running total.
    #[test]
    fn each_overload_event_reports_its_own_dropped_backlog_and_the_total() {
        let run = serve(
            |options, emit| {
                flood(options, emit, 0)?;
                shed(options, 0)?;
                flood(options, emit, 1)?;
                shed(options, 1)?;
                emit(2, "public", Some(SNAPSHOT.into()), now(options))?;
                Ok(())
            },
            |v| {
                let dir = std::path::Path::new(v["core_wal"].as_str().unwrap())
                    .parent()
                    .unwrap()
                    .join("runlog");
                v["runlog"] = serde_json::json!({ "directory": dir });
            },
        );
        let report = run.report.as_ref().unwrap();
        let dir = run.dir.path().join("runlog");
        let mut events = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("runlog-")
            {
                for line in std::fs::read_to_string(path).unwrap().lines() {
                    let v: serde_json::Value = serde_json::from_str(line).unwrap();
                    if v["reason"] == "reconnect_ingress_overload" {
                        events.push(v);
                    }
                }
            }
        }
        events.sort_by_key(|e| e["seq"].as_u64());
        assert_eq!(events.len(), 2, "{events:?}");
        let value = |e: &serde_json::Value, k: &str| e["values"][k].as_u64().unwrap();
        assert!(value(&events[0], "dropped") > 0, "{events:?}");
        assert!(value(&events[1], "dropped") > 0, "{events:?}");
        assert_eq!(
            value(&events[0], "dropped_total"),
            value(&events[0], "dropped")
        );
        assert_eq!(
            value(&events[1], "dropped_total"),
            value(&events[0], "dropped") + value(&events[1], "dropped")
        );
        assert_eq!(value(&events[1], "dropped_total"), report.shed_records);
    }

    #[test]
    fn repeated_public_overload_stops_the_service_fail_safe() {
        let run = serve(
            |options, emit| {
                flood(options, emit, 0)?;
                shed(options, 0)?;
                flood(options, emit, 1)?;
                // The service stops; nothing more is accepted.
                std::thread::sleep(Duration::from_millis(500));
                Ok(())
            },
            |v| v["public_overload"] = serde_json::json!({"maximum": 1, "window_ms": 300_000}),
        );
        let error = run.report.as_ref().err().unwrap();
        assert!(error.contains("overload"), "{error}");
        assert!(run.core_has("Trip", "public_ingress_overload"));
    }

    #[test]
    fn private_overload_stops_the_service_at_once() {
        let run = serve(
            |options, emit| {
                if !options.private {
                    // A quiet public connection.
                    std::thread::sleep(Duration::from_secs(2));
                    return Ok(());
                }
                for _ in 0..1_000_000 {
                    if emit(0, "private_heartbeat", None, now(options)).is_err() {
                        let _ = emit(0, "private_disconnect", None, now(options));
                        return Err("private evidence refused".into());
                    }
                }
                Err("the service kept up with the flood".into())
            },
            |v| v["private"] = true.into(),
        );
        let error = run.report.as_ref().err().unwrap();
        assert!(error.contains("private"), "{error}");
        assert!(
            run.faults().iter().any(|f| f.contains("overload")),
            "{:?}",
            run.faults()
        );
    }

    #[test]
    fn public_only_backlog_is_bounded() {
        let run = serve(
            |options, emit| {
                let read = now(options);
                emit(0, "public", Some(SNAPSHOT.into()), read)?;
                // Read long ago: the service holds these well past the bound.
                std::thread::sleep(Duration::from_millis(300));
                for i in 1..=3 {
                    emit(0, "public", Some(delta(i)), read + i)?;
                }
                shed(options, 0)?;
                emit(1, "public", Some(SNAPSHOT.into()), now(options))?;
                Ok(())
            },
            |v| v["public_overload"] = serde_json::json!({"maximum_backlog_ms": 100}),
        );
        let report = run.report.as_ref().unwrap();
        assert!(report.failures >= 1);
        assert!(run.core_has("BookInvalid", "public_ingress_overload"));
    }

    /// Live soak 2, PF_XBTUSD: Kraken delivers bursts of 3 600+ book messages
    /// within a few hundred milliseconds, and the 4096-record queue of the
    /// example overflowed twice in 20 minutes. The example configuration must
    /// absorb an 8000-record burst, emitted as fast as the worker can queue
    /// it, without an overload.
    #[test]
    fn an_8000_record_burst_fits_the_example_ingress_queue() {
        let run = serve(
            |options, emit| {
                let deltas: Vec<String> = (1..=8000).map(delta).collect();
                emit(0, "public", Some(SNAPSHOT.into()), now(options))?;
                for delta in deltas {
                    emit(0, "public", Some(delta), now(options))
                        .map_err(|e| format!("burst refused: {e}"))?;
                }
                Ok(())
            },
            |v| {
                let example: serde_json::Value = serde_json::from_str(include_str!(
                    "../../../archive/kraken/examples/kraken-service.json"
                ))
                .unwrap();
                // The example's queue and group commit, not the flood setup.
                v["queue_capacity"] = example["queue_capacity"].clone();
                v["wal_group_commit"] = example["wal_group_commit"].clone();
                // Queue capacity is under test, not the backlog age bound of
                // a slow debug build, nor the loop-gap bound that a slow or
                // busy host can pass while it drains the burst (a clock jump
                // sheds the backlog, which is not what this test is about).
                v["public_overload"]["maximum_backlog_ms"] = 600_000.into();
                v["clock_jump"] = serde_json::json!({
                    "maximum_skew_ms": 300_000,
                    "maximum_loop_gap_ms": 600_000
                });
            },
        );
        let report = run.report.as_ref().unwrap();
        assert_eq!(
            (report.records, report.failures, report.shed_records),
            (8001, 0, 0),
            "{:?}",
            run.faults()
        );
        assert!(!run.core_has("BookInvalid", "public_ingress_overload"));
    }

    /// The memory cost stated at `DEFAULT_QUEUE_CAPACITY`: each slot holds a
    /// queued `Result<Record, _>` and its stamp; the parsed payload of a
    /// public frame is dropped before it is queued.
    #[test]
    fn the_default_ingress_queue_costs_tens_of_mebibytes() {
        let slot = std::mem::size_of::<crate::Result<Record>>() + 8;
        assert!(slot <= super::INGRESS_SLOT_BYTES, "{slot}");
        let preallocated = super::DEFAULT_QUEUE_CAPACITY * super::INGRESS_SLOT_BYTES;
        assert!(preallocated <= 10 << 20, "{preallocated}");
        // A full queue of typical book deltas (~150-byte raw frames, plus
        // the symbol and kind strings).
        let full = preallocated + super::DEFAULT_QUEUE_CAPACITY * (delta(1).len() + 64);
        assert!(full <= 32 << 20, "{full}");
    }

    /// Scripted stand-in for the driver's emergency exit: records what the
    /// service had made durable when it asked for the exit, and settles
    /// after `steps` steps (never, with None), or fails.
    struct ScriptedExit {
        core_wal: std::path::PathBuf,
        steps: Option<u32>,
        fail: bool,
        seen: Arc<std::sync::Mutex<Vec<String>>>,
        taken: u32,
    }
    impl super::StopExit for ScriptedExit {
        fn step(
            &mut self,
            engine: &mut mm_core::engine::Engine,
            _: &mut crate::session::Session,
        ) -> crate::Result<()> {
            if self.taken == 0 {
                // The halt that selects the cancel plan is on disk first.
                let durable: Vec<String> = mm_core::journal::Journal::read(&self.core_wal, 1 << 23)
                    .unwrap()
                    .into_iter()
                    .filter_map(|r| r.payload.get("Trip").map(|t| t["reason"].to_string()))
                    .collect();
                let mut seen = self.seen.lock().unwrap();
                seen.push(format!("durable {}", durable.join(",")));
                seen.push(format!(
                    "halted {}",
                    engine
                        .state()
                        .halted
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(",")
                ));
            }
            self.taken += 1;
            if self.fail {
                return Err("cancel transport failed".into());
            }
            Ok(())
        }
        fn settled(&self, _: &mm_core::engine::Engine, _: u64) -> crate::Result<bool> {
            Ok(self.steps.is_some_and(|n| self.taken >= n))
        }
    }

    fn scripted_exit(
        dir: &tempfile::TempDir,
        steps: Option<u32>,
        fail: bool,
    ) -> (Box<ScriptedExit>, Arc<std::sync::Mutex<Vec<String>>>) {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Box::new(ScriptedExit {
                core_wal: dir.path().join("core.wal"),
                steps,
                fail,
                seen: seen.clone(),
                taken: 0,
            }),
            seen,
        )
    }

    fn stop_exit_log(run: &Run) -> Vec<serde_json::Value> {
        let dir = run.dir.path().join("runlog");
        let mut events = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("runlog-")
            {
                for line in std::fs::read_to_string(path).unwrap().lines() {
                    let v: serde_json::Value = serde_json::from_str(line).unwrap();
                    if v["category"] == "emergency"
                        && v["reason"].as_str().unwrap().starts_with("stop_exit")
                    {
                        events.push(v);
                    }
                }
            }
        }
        events
    }

    fn repeated_overload(options: &Options, emit: &mut Emit<'_>) -> crate::Result<()> {
        flood(options, emit, 0)?;
        shed(options, 0)?;
        flood(options, emit, 1)?;
        std::thread::sleep(Duration::from_millis(500));
        Ok(())
    }
    fn one_overload_allowed(v: &mut serde_json::Value) {
        v["public_overload"] = serde_json::json!({"maximum": 1, "window_ms": 300_000});
    }

    /// Review 2 §2: a repeated public overload stopped the service with its
    /// resting orders left to the venue deadman. The halt is now durable,
    /// then the kernel's emergency cancels get one bounded attempt, then the
    /// service stops with the overload error.
    #[test]
    fn repeated_public_overload_cancels_before_the_service_stops() {
        let dir = tempfile::tempdir().unwrap();
        let (exit, seen) = scripted_exit(&dir, Some(3), false);
        let run = serve_exit(repeated_overload, one_overload_allowed, exit, dir);
        let error = run.report.as_ref().err().unwrap();
        assert!(error.contains("overload"), "{error}");
        let seen = seen.lock().unwrap().clone();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert!(seen[0].contains("public_ingress_overload"), "{seen:?}");
        assert!(seen[1].contains("public_ingress_overload"), "{seen:?}");
        let log = stop_exit_log(&run);
        assert_eq!(log.len(), 1, "{log:?}");
        assert_eq!(log[0]["reason"], "stop_exit_settled");
        assert_eq!(log[0]["values"]["steps"], 3);
    }

    #[test]
    fn private_overload_cancels_before_the_service_stops() {
        let dir = tempfile::tempdir().unwrap();
        let (exit, seen) = scripted_exit(&dir, Some(1), false);
        let run = serve_exit(
            |options, emit| {
                if !options.private {
                    std::thread::sleep(Duration::from_secs(2));
                    return Ok(());
                }
                for _ in 0..1_000_000 {
                    if emit(0, "private_heartbeat", None, now(options)).is_err() {
                        let _ = emit(0, "private_disconnect", None, now(options));
                        return Err("private evidence refused".into());
                    }
                }
                Err("the service kept up with the flood".into())
            },
            |v| v["private"] = true.into(),
            exit,
            dir,
        );
        let error = run.report.as_ref().err().unwrap();
        assert!(error.contains("private"), "{error}");
        let seen = seen.lock().unwrap().clone();
        assert!(seen[0].contains("private_connection_lost"), "{seen:?}");
        assert_eq!(stop_exit_log(&run)[0]["reason"], "stop_exit_settled");
    }

    /// An exit that cannot finish is bounded by the request timeout; the
    /// service still stops with its own error and the deadman stays the
    /// fallback.
    #[test]
    fn an_exit_that_does_not_settle_is_bounded_by_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let (exit, _) = scripted_exit(&dir, None, false);
        let started = Instant::now();
        let run = serve_exit(
            repeated_overload,
            |v| {
                one_overload_allowed(v);
                v["timeout_ms"] = 300.into();
            },
            exit,
            dir,
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let error = run.report.as_ref().err().unwrap();
        assert!(error.contains("overload"), "{error}");
        let log = stop_exit_log(&run);
        assert_eq!(log[0]["reason"], "stop_exit_timed_out", "{log:?}");
    }

    #[test]
    fn a_failed_exit_still_stops_with_the_original_error() {
        let dir = tempfile::tempdir().unwrap();
        let (exit, _) = scripted_exit(&dir, None, true);
        let run = serve_exit(repeated_overload, one_overload_allowed, exit, dir);
        let error = run.report.as_ref().err().unwrap();
        assert!(error.contains("overload"), "{error}");
        let log = stop_exit_log(&run);
        assert_eq!(log[0]["reason"], "stop_exit_failed", "{log:?}");
        assert!(
            log[0]["detail"]
                .as_str()
                .unwrap()
                .contains("cancel transport failed")
        );
    }

    /// The configured alert file gets one line per overload fault, the
    /// overload halt and the service error, from the production loop.
    #[test]
    fn overloads_halts_and_the_stop_reach_the_alert_file() {
        let run = serve(repeated_overload, |v| {
            one_overload_allowed(v);
            let file = std::path::Path::new(v["core_wal"].as_str().unwrap())
                .parent()
                .unwrap()
                .join("alerts.jsonl");
            v["alerts"] = serde_json::json!({ "file": file });
        });
        assert!(run.report.is_err());
        let alerts: Vec<crate::alerts::Alert> =
            std::fs::read_to_string(run.dir.path().join("alerts.jsonl"))
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
        use crate::alerts::Kind;
        let count = |kind: Kind, needle: &str| {
            alerts
                .iter()
                .filter(|a| a.kind == kind && a.reason.contains(needle))
                .count()
        };
        assert_eq!(
            count(Kind::Overload, "backlog of connection"),
            2,
            "{alerts:?}"
        );
        assert_eq!(
            count(Kind::Overload, "public_ingress_overload"),
            1,
            "{alerts:?}"
        );
        assert_eq!(count(Kind::ServiceError, "overloaded"), 1, "{alerts:?}");
        assert_eq!(alerts.last().unwrap().kind, Kind::ServiceError);
    }

    #[test]
    fn overload_window_counts_only_recent_events() {
        let mut window = super::OverloadWindow::new(3, Duration::from_secs(300));
        let t = Instant::now();
        assert!(!window.exceeded(t));
        assert!(!window.exceeded(t + Duration::from_secs(1)));
        assert!(!window.exceeded(t + Duration::from_secs(2)));
        // The fourth within five minutes stops the service.
        assert!(window.exceeded(t + Duration::from_secs(3)));
        let mut window = super::OverloadWindow::new(3, Duration::from_secs(300));
        for minute in 0..10 {
            assert!(!window.exceeded(t + Duration::from_secs(minute * 120)));
        }
    }
}

#[cfg(test)]
#[path = "daemon_throughput.rs"]
mod throughput_tests;

#[cfg(test)]
mod cooldown_clear_tests {
    //! The offline operator release of a persisted rate-limit cooldown.
    use super::{ConfigFile, clear_request_cooldown};
    use mm_core::engine::{Engine, Event};

    fn config(dir: &std::path::Path) -> ConfigFile {
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = dir.join("stop").to_str().unwrap().into();
        v["runlog"] = serde_json::json!({"directory": dir.join("runlog")});
        v["alerts"] = serde_json::json!({"file": dir.join("alerts.jsonl")});
        serde_json::from_value(v).unwrap()
    }
    /// A core WAL whose last run recorded an IP ban without Retry-After.
    fn banned(config: &ConfigFile) -> u64 {
        let mut engine = Engine::create(
            &config.core_wal,
            config.core.clone(),
            config.maximum_record_bytes,
        )
        .unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        engine
            .apply(Event::RequestThrottled {
                upper_server_ms: 1_000,
                retry_after_ms: None,
                ban: true,
            })
            .unwrap();
        engine.commit_pending().unwrap();
        engine.state().requests.budget.blocked_until_ms
    }
    fn recorded(config: &ConfigFile) -> (u64, u32) {
        let engine = Engine::resume(&config.core_wal, config.maximum_record_bytes).unwrap();
        let budget = &engine.state().requests.budget;
        (budget.blocked_until_ms, budget.throttle_streak)
    }
    fn read(path: &std::path::Path) -> String {
        let mut text = String::new();
        for entry in std::fs::read_dir(path).unwrap() {
            text += &std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
        }
        text
    }

    #[test]
    fn an_operator_release_is_a_core_wal_record_a_runlog_event_and_an_alert() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let until = banned(&config);
        assert_eq!(
            until,
            1_000 + mm_core::request_budget::DOCUMENTED_MAXIMUM_BAN_MS
        );
        let cleared = clear_request_cooldown(&config, until, "venue support confirmed").unwrap();
        assert_eq!(cleared.blocked_until_ms, until);
        assert!(cleared.guide.contains("--blocked-until-ms"));
        assert_eq!(recorded(&config), (0, 0));
        // The record itself, with its note, survives replay.
        let core = std::fs::read(&config.core_wal).unwrap();
        let text = String::from_utf8_lossy(&core);
        assert!(text.contains("ClearRequestCooldown"));
        assert!(text.contains("venue support confirmed"));
        let alerts = std::fs::read_to_string(dir.path().join("alerts.jsonl")).unwrap();
        assert!(alerts.contains("\"cooldown_cleared\""), "{alerts}");
        assert!(alerts.contains("venue support confirmed"), "{alerts}");
        let runlog = read(&dir.path().join("runlog"));
        assert!(runlog.contains("request_cooldown_cleared"), "{runlog}");
        // Nothing left to clear.
        let error = clear_request_cooldown(&config, until, "again").unwrap_err();
        assert!(error.contains("nothing was cleared"), "{error}");
    }

    #[test]
    fn a_release_is_refused_unless_it_names_the_recorded_cooldown_with_a_note() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let until = banned(&config);
        let error = clear_request_cooldown(&config, until - 1, "checked").unwrap_err();
        assert!(error.contains("nothing was cleared"), "{error}");
        for note in ["", "   ", "line\nbreak"] {
            let error = clear_request_cooldown(&config, until, note).unwrap_err();
            assert!(error.contains("operator note"), "{error}");
        }
        let long = "x".repeat(mm_core::engine::MAXIMUM_OPERATOR_NOTE_CHARS + 1);
        assert!(clear_request_cooldown(&config, until, &long).is_err());
        assert_eq!(recorded(&config), (until, 1));
        assert!(!dir.path().join("alerts.jsonl").exists());
    }

    #[test]
    fn a_release_is_refused_during_a_compliance_halt() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let until = banned(&config);
        std::fs::write(dir.path().join(crate::network::HALT_FILE), b"{}").unwrap();
        let error = clear_request_cooldown(&config, until, "checked").unwrap_err();
        assert!(error.contains("compliance halt"), "{error}");
        assert_eq!(recorded(&config), (until, 1));
    }

    #[test]
    fn a_release_is_refused_while_the_service_holds_the_core_wal() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let until = banned(&config);
        let running = Engine::resume(&config.core_wal, config.maximum_record_bytes).unwrap();
        assert!(clear_request_cooldown(&config, until, "checked").is_err());
        drop(running);
        assert_eq!(recorded(&config), (until, 1));
    }
}
#[cfg(test)]
mod operator_halt_clear_tests {
    //! Review 7 (C2): `external_algo_order` and `margin_call` latched with
    //! no way to release them short of a new WAL. The offline release.
    use super::{ConfigFile, clear_operator_halt};
    use mm_core::engine::{Engine, Event};

    fn config(dir: &std::path::Path) -> ConfigFile {
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = dir.join("stop").to_str().unwrap().into();
        v["runlog"] = serde_json::json!({"directory": dir.join("runlog")});
        serde_json::from_value(v).unwrap()
    }
    /// A core WAL whose last run latched `halts`.
    fn latched(config: &ConfigFile, halts: &[&str]) {
        let mut engine = Engine::create(
            &config.core_wal,
            config.core.clone(),
            config.maximum_record_bytes,
        )
        .unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        for halt in halts {
            engine
                .apply(Event::Trip {
                    reason: (*halt).into(),
                })
                .unwrap();
        }
        engine.commit_pending().unwrap();
    }
    fn halted(config: &ConfigFile) -> Vec<String> {
        let engine = Engine::resume(&config.core_wal, config.maximum_record_bytes).unwrap();
        engine.state().halted.iter().cloned().collect()
    }

    #[test]
    fn both_operator_halts_clear_offline_with_a_wal_record_and_relock_the_account() {
        assert_eq!(
            mm_core::engine::OPERATOR_CLEARED_HALTS,
            [
                crate::session::EXTERNAL_ALGO_HALT,
                crate::session::MARGIN_CALL_HALT
            ]
        );
        for halt in mm_core::engine::OPERATOR_CLEARED_HALTS {
            let dir = tempfile::tempdir().unwrap();
            let config = config(dir.path());
            latched(&config, &[halt, "account_refresh_required"]);
            let cleared =
                clear_operator_halt(&config, halt, halt, "no algo orders left at the venue")
                    .unwrap();
            assert_eq!(cleared.halt, halt);
            assert!(cleared.guide.contains("--confirm-halt"));
            let now = halted(&config);
            assert!(!now.contains(&halt.to_string()), "{now:?}");
            // Other halts stay; the account is locked until reconciled.
            assert!(now.contains(&"account_refresh_required".to_string()));
            assert!(now.contains(&"reconciliation_required".to_string()));
            let core = std::fs::read(&config.core_wal).unwrap();
            let text = String::from_utf8_lossy(&core);
            assert!(text.contains("ClearOperatorHalt"));
            assert!(text.contains("no algo orders left at the venue"));
            let mut runlog = String::new();
            for entry in std::fs::read_dir(dir.path().join("runlog")).unwrap() {
                runlog += &std::fs::read_to_string(entry.unwrap().path()).unwrap_or_default();
            }
            assert!(runlog.contains("operator_halt_cleared"), "{runlog}");
            // Nothing left to clear.
            let error = clear_operator_halt(&config, halt, halt, "again").unwrap_err();
            assert!(error.contains("not latched"), "{error}");
        }
    }

    #[test]
    fn any_other_halt_an_unconfirmed_or_unnoted_release_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let others = [
            "account_refresh_required",
            "private_stream_gap",
            "compliance_halt",
            "shutdown_requested",
            "reconciliation_required",
            "recovery_not_converging",
        ];
        let mut all = others.to_vec();
        all.push("margin_call");
        latched(&config, &all);
        let before = halted(&config);
        for halt in others {
            let error = clear_operator_halt(&config, halt, halt, "checked").unwrap_err();
            assert!(error.contains("not released by an operator"), "{error}");
            // The kernel refuses it too, whoever asks.
            let mut engine = Engine::resume(&config.core_wal, config.maximum_record_bytes).unwrap();
            assert!(
                engine
                    .apply(Event::ClearOperatorHalt {
                        reason: halt.into(),
                        note: "checked".into(),
                    })
                    .is_err()
            );
        }
        let error = clear_operator_halt(&config, "margin_call", "external_algo_order", "checked")
            .unwrap_err();
        assert!(error.contains("does not repeat"), "{error}");
        for note in ["", "  ", "two\nlines"] {
            let error =
                clear_operator_halt(&config, "margin_call", "margin_call", note).unwrap_err();
            assert!(error.contains("operator note"), "{error}");
        }
        std::fs::write(dir.path().join(crate::network::HALT_FILE), b"{}").unwrap();
        let error =
            clear_operator_halt(&config, "margin_call", "margin_call", "checked").unwrap_err();
        assert!(error.contains("compliance halt"), "{error}");
        std::fs::remove_file(dir.path().join(crate::network::HALT_FILE)).unwrap();
        let running = Engine::resume(&config.core_wal, config.maximum_record_bytes).unwrap();
        assert!(clear_operator_halt(&config, "margin_call", "margin_call", "checked").is_err());
        drop(running);
        assert_eq!(halted(&config), before);
    }
}
#[cfg(test)]
mod venue_io_tests;
#[cfg(test)]
mod release_file_tests {
    /// A release in its own file is read under its own bound and only with
    /// the sha256 the config names; never together with an inline one.
    #[test]
    fn a_release_file_is_loaded_only_with_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let build: crate::observation_bridge::ReleaseBuild = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/release-build-kraken.json"
        ))
        .unwrap();
        let release = serde_json::to_vec(&build.build().unwrap()).unwrap();
        let release_path = dir.path().join("release.json");
        std::fs::write(&release_path, &release).unwrap();
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-shadow.json"
        ))
        .unwrap();
        let write = |v: &serde_json::Value| {
            let p = dir.path().join("config.json");
            std::fs::write(&p, serde_json::to_vec(v).unwrap()).unwrap();
            p
        };
        let file = |sha256: String, maximum_bytes: u64| serde_json::json!({"path": release_path, "sha256": sha256, "maximum_bytes": maximum_bytes});
        let sha = crate::passive_replay::sha256_hex(&release);
        v["model_release_file"] = file(sha.clone(), 1 << 26);
        let loaded = super::load(&write(&v), 1 << 20).unwrap();
        assert!(loaded.model_release.is_some());
        assert!(loaded.model_release_file.is_none());
        v["model_release_file"] = file("0".repeat(64), 1 << 26);
        assert!(
            super::load(&write(&v), 1 << 20)
                .err()
                .unwrap()
                .contains("sha256")
        );
        v["model_release_file"] = file(sha.clone(), 100);
        assert!(
            super::load(&write(&v), 1 << 20)
                .err()
                .unwrap()
                .contains("bound")
        );
        v["model_release_file"] = file(sha, 1 << 26);
        v["model_release"] = serde_json::to_value(loaded.model_release).unwrap();
        assert!(
            super::load(&write(&v), 1 << 24)
                .err()
                .unwrap()
                .contains("exclusive")
        );
    }
}
