Warning: truncated output (original token count: 64431)
Total output lines: 5946

//! Single-writer evidence service with bounded stream workers and durable raw input.
//! Runs observation/recovery ingress; it never synthesizes model or account permits.
use crate::{
    Result,
    execution::Binding,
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
    /// Sized for venue bursts (3 600+ book messages within a few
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
/// About 16x the largest burst in the recorded Binance throughput profile.
/// Memory: 65 536 preallocated slots of `INGRESS_SLOT_BYTES` (about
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
/// Longest normal interval between reference/mark pushes: ticker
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
    let delivery = execution.recovery.health_ttl_ms;
    if delivery > MAXIMUM_EXECUTION_DELIVERY_MS {
        return Err(format!(
            "execution.recovery.health_ttl_ms ({delivery}) exceeds \
             {MAXIMUM_EXECUTION_DELIVERY_MS} ms: it bounds how late market and account \
             evidence may be applied"
        ));
    }
    match maximum_market_age_ns {
        None if !execution.emergency_only => {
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
///   three quarters of the Binance USD-M request-weight pool (`binance_request_load::check`):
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
    // The active adapter is Binance USD-M; these are the stream request
    // classes charged to the core admission budget.
    let stream_kinds = [
        Kind::WsConnect,
        Kind::WsMessage,
        Kind::PublicRead,
        Kind::ListenKey,
    ];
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
        crate::binance_request_load::check(&config.binding, recovery, interval)?;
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
/// Binance closes a connection that sends no ping for a minute.
const BINANCE_MAXIMUM_PING_INTERVAL_MS: u64 = 60_000;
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
        if ping > BINANCE_MAXIMUM_PING_INTERVAL_MS {
            return Err(format!(
                "ping_interval_ms ({ping}) exceeds the Binance limit of \
                 {BINANCE_MAXIMUM_PING_INTERVAL_MS} ms between pings"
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
        // A service that can hold orders must be able to leave; refuse to
        // start rather than discover the missing capability in an emergency.
        if let Some(execution) = &self.execution {
            self.core.contract.validate_safe_exit()?;
            deadman_request_load(&self.core)?;
            if !self.private {
                return Err("execution requires private evidence".into());
            }
            validate_execution_freshness(
                execution,
                self.model_release
                    .as_ref()
                    .map(|release| release.maximum_market_age_ns),
            )?;
            execution.recovery.validate()?;
            validate_execution_timing(self, execution)?;
        }
        if mm_core::joint::controller::fingerprint(&self.core.contract)?
            != mm_core::joint::controller::fingerprint(&self.binding.contract)?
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
    run_claimed(config, resume, duration, None, false)
}
/// Run the explicit public-data decision diagnostic. The process is fenced
/// from private feeds, command sockets and venue execution before startup.
pub fn run_shadow(config: ConfigFile, resume: bool, duration: Option<Duration>) -> Result<Report> {
    run_claimed(config, resume, duration, None, true)
}
pub(crate) fn run_claimed(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
    decision_shadow: bool,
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
        decision_shadow,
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
        false,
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
    decision_shadow: bool,
) -> Result<Report> {
    use crate::runlog::{Category, Event as Log, Reason, Stage};
    config.validate()?;
    if decision_shadow
        && (config.private || config.execution.is_some() || config.control_socket.is_some())
    {
        return Err(
            "Decision Shadow requires private=false and no execution or control socket".into(),
        );
    }
    if decision_shadow && config.model_release.is_none() {
        return Err(
            "Decision Shadow requires a complete calibrated ModelRelease; use serve for public recording".into(),
        );
    }
    // A resumed WAL's deployment binding is part of its persisted identity.
    // Inspect it read-only before recovery can repair a torn tail, quarantine
    // checkpoint files, append Restart, create evidence WALs, or arm egress.
    if resume {
        let state = Engine::inspect_state(&config.core_wal, config.maximum_record_bytes)?;
        config.binding.check_state(&state)?;
    }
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
    let hash = mm_core::joint::controller::fingerprint(&config.binding)?;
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
    let mut session = Session::new(config.binding.clone(), &engine)?;
    if decision_shadow {
        session.enable_decision_shadow();
    }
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
                    .detail(&path.file_name().unwrap_or_default().to_string_loss…34431 tokens truncated…tract"]["fee_schedule"] = schedule.clone();
            });
            let mut registry = crate::registry::AdapterRegistry::new();
            registry.register("binance".into(), Box::new(Scripted(script)));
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
        registry.register("binance".into(), Box::new(Scripted(script)));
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

    /// Once the core WAL reached its safety reserve,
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
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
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
            "binance".into(),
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
    //! The ingress queue filled after sustained load and the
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

    const SNAPSHOT: &str =
        r#"{"lastUpdateId":1000,"bids":[["50000.0","1.000"]],"asks":[["50010.0","1.000"]]}"#;

    fn delta(i: u64) -> String {
        serde_json::json!({"e":"depthUpdate","s":"BTCUSDC","U":999+i,"u":1000+i,"pu":999+i,
            "b":[["50000.0",format!("{}.000",i)]],"a":[],"E":1612269825817u64+i,"T":1612269825817u64+i})
        .to_string()
    }

    /// Emits (connection, kind, raw, receive_ns) and sees the service's answer.
    type Emit<'a> = dyn FnMut(u32, &str, Option<String>, u64) -> crate::Result<()> + 'a;
    type Script = fn(&Options, &mut Emit<'_>) -> crate::Result<()>;

    #[derive(Debug)]
    struct Flooding(Script);
    impl crate::ExecutionAdapter for Flooding {
        fn key(&self) -> &str {
            "binance"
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
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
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
        registry.register("binance".into(), Box::new(Flooding(script)));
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
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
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
        registry.register("binance".into(), Box::new(Flooding(script)));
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

    /// A venue can deliver bursts of thousands of book messages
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
                let example: serde_json::Value =
                    serde_json::from_str(include_str!("../../../examples/binance-service.json"))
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
        let mut v: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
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
