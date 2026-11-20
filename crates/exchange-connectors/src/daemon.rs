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
    pub model_release: Option<mm_core::contracts::ModelRelease>,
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
    /// Read-only status socket (`<instance>/status.sock`). Absent: no status
    /// endpoint is served; `mm status`/`mm monitor` cannot connect.
    #[serde(default)]
    pub status_socket: Option<PathBuf>,
    #[serde(default)]
    pub execution: Option<crate::driver::Config>,
    /// Local maximum accepted rule age; the exchange does not promise a TTL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_rules: Option<stream::OfficialRulesPolicy>,
    /// Explicit public request ownership/time bounds for a run without execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_requests: Option<PublicRequestPolicy>,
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
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicRequestPolicy {
    pub bootstrap: crate::bootstrap::Policy,
    pub server_uncertainty_ms: u64,
}
/// Read-only admission still belongs to the same durable Core budget.
/// The initial quiet interval proves exclusive fresh windows; it does not
/// manufacture a server counter or authorize orders.
struct PublicRequests {
    policy: PublicRequestPolicy,
    proof: crate::bootstrap::Proof,
    proof_hash: String,
    timeout_ms: u64,
    origin: Instant,
    base_ns: u64,
    maintenance_ms: Option<u64>,
    available: bool,
    bootstrap_pending: bool,
}
impl PublicRequests {
    fn time(&self, wall_ms: u64, dispatch: bool) -> Result<mm_core::request_budget::TimeRange> {
        let extra = if dispatch {
            self.timeout_ms
                .checked_mul(2)
                .ok_or("public request timing overflow")?
        } else {
            0
        };
        Ok(mm_core::request_budget::TimeRange {
            lower_ms: wall_ms.saturating_sub(self.policy.server_uncertainty_ms),
            upper_ms: wall_ms
                .checked_add(self.policy.server_uncertainty_ms)
                .and_then(|now| now.checked_add(extra))
                .ok_or("public request timing overflow")?,
        })
    }
    fn new(
        engine: &mut Engine,
        policy: &PublicRequestPolicy,
        timeout_ms: u64,
        origin: Instant,
        base_ns: u64,
        wall_ms: u64,
    ) -> Result<Self> {
        let time = mm_core::request_budget::TimeRange {
            lower_ms: wall_ms.saturating_sub(policy.server_uncertainty_ms),
            upper_ms: wall_ms
                .checked_add(policy.server_uncertainty_ms)
                .ok_or("public bootstrap clock overflow")?,
        };
        let proof = crate::bootstrap::prepare(engine, &policy.bootstrap, time)?;
        let bootstrap_pending =
            time.lower_ms < engine.state().requests.budget.latest_server_lower_ms;
        if !bootstrap_pending {
            crate::bootstrap::commit(engine, &proof)?;
            engine.commit_pending()?;
        }
        let proof_hash = mm_core::joint::controller::fingerprint(&proof)?;
        Ok(Self {
            policy: policy.clone(),
            proof,
            proof_hash,
            timeout_ms,
            origin,
            base_ns,
            maintenance_ms: None,
            available: false,
            bootstrap_pending,
        })
    }
    fn reset(&mut self) {
        self.bootstrap_pending = true;
        self.available = false;
        self.maintenance_ms = None;
    }
    fn tick(&mut self, engine: &mut Engine, wall_ms: u64) -> Result<bool> {
        if self
            .maintenance_ms
            .is_none_or(|last| wall_ms < last || wall_ms.saturating_sub(last) >= 100)
        {
            self.available = self.refresh(engine, wall_ms)?;
            self.maintenance_ms = Some(wall_ms);
        }
        Ok(self.available
            && wall_ms.saturating_sub(self.policy.server_uncertainty_ms)
                >= engine.state().requests.budget.blocked_until_ms)
    }
    fn refresh(&mut self, engine: &mut Engine, wall_ms: u64) -> Result<bool> {
        let time = self.time(wall_ms, true)?;
        if engine.state().requests.budget.version != self.proof.version {
            self.reset();
        }
        if self.bootstrap_pending {
            // A wall-clock regression cannot lower the canonical server bound.
            // Keep admission closed until a valid new quiet interval exists.
            if time.lower_ms < engine.state().requests.budget.latest_server_lower_ms {
                return Ok(false);
            }
            let proof = crate::bootstrap::prepare(engine, &self.policy.bootstrap, time)?;
            crate::bootstrap::commit(engine, &proof)?;
            engine.commit_pending()?;
            self.proof_hash = mm_core::joint::controller::fingerprint(&proof)?;
            self.proof = proof;
            self.bootstrap_pending = false;
        }
        if !crate::bootstrap::ready(&self.proof, time) {
            return Ok(false);
        }
        let budget = &engine.state().requests.budget;
        if budget.version != self.proof.version {
            return Err("public request rules changed after bootstrap".into());
        }
        let mut next = budget.clone();
        next.open_exclusive_windows(time, self.proof.exclusive_since_ms)?;
        if mm_core::joint::controller::fingerprint(&next.usage)?
            != mm_core::joint::controller::fingerprint(&budget.usage)?
            || next.ready != budget.ready
        {
            engine.apply(Event::RequestExclusiveWindows {
                time,
                exclusive_since_ms: self.proof.exclusive_since_ms,
                proof_hash: self.proof_hash.clone(),
            })?;
        }
        let mut next = engine.state().requests.budget.clone();
        next.retire_completed(time)?;
        next.retire_service_windows(time)?;
        if next.reservations.len() != engine.state().requests.budget.reservations.len() {
            engine.apply(Event::RetireRequests { time })?;
        }
        Ok(time.lower_ms >= engine.state().requests.budget.blocked_until_ms)
    }
    fn admit(
        &mut self,
        engine: &mut Engine,
        kind: mm_core::service::Kind,
        wall_ms: u64,
    ) -> Result<crate::broker::Ticket> {
        use mm_core::service::Kind;
        if !matches!(
            kind,
            Kind::QueryWeighted { weight: 1 }
                | Kind::WsConnect
                | Kind::WsMessage
                | Kind::PublicRead
        ) {
            return Err("public request broker refuses private or mutation capability".into());
        }
        let ready = self.refresh(engine, wall_ms)?;
        if !ready && kind != Kind::WsMessage {
            return Err("public request bootstrap or cooldown pending".into());
        }
        let time = self.time(wall_ms, true)?;
        if !crate::bootstrap::ready(&self.proof, time) {
            return Err("public request bootstrap pending".into());
        }
        let admitted = Instant::now();
        let now_ns = self
            .base_ns
            .checked_add(
                u64::try_from(admitted.saturating_duration_since(self.origin).as_nanos())
                    .map_err(|_| "public request clock overflow")?,
            )
            .ok_or("public request clock overflow")?;
        let id = engine
            .state()
            .last_service_id
            .checked_add(1)
            .ok_or("public service id overflow")?;
        engine.apply(Event::ServiceAttempt(mm_core::service::Attempt {
            id,
            kind,
            request_hash: crate::hash(
                format!("public:{kind:?}:{id}:{}", self.proof_hash).as_bytes(),
            ),
            now_ns,
            accounting_time: time,
        }))?;
        // Ticket may reach a socket only after both raw and Core barriers.
        engine.commit_pending()?;
        let expires = admitted
            .checked_add(Duration::from_millis(self.timeout_ms))
            .ok_or("public ticket expiry overflow")?;
        Ok(crate::broker::Ticket { id, expires })
    }
    fn finish(
        &mut self,
        engine: &mut Engine,
        id: u64,
        evidence: Option<String>,
        status: Option<u16>,
        retry_after: Option<u64>,
        wall_ms: u64,
    ) -> Result<()> {
        if !engine.state().services.contains_key(&id) {
            return Ok(());
        }
        engine.apply(Event::ServiceResult {
            id,
            evidence_hash: evidence,
        })?;
        let time = self.time(wall_ms, false)?;
        if matches!(status, Some(418 | 429)) {
            engine.apply(Event::RequestThrottled {
                upper_server_ms: time.upper_ms,
                retry_after_ms: retry_after.map(|seconds| seconds.saturating_mul(1000)),
                ban: status == Some(418),
            })?;
        } else if status.is_some_and(|value| (200..300).contains(&value)) {
            crate::execution::settle_throttle(engine, time.lower_ms)?;
        }
        Ok(())
    }
    fn observe(&self, engine: &mut Engine, usage: ObservedUsage) -> Result<()> {
        if usage.sent_ms > usage.received_ms {
            return Err("official usage wall time reversed".into());
        }
        let time = mm_core::request_budget::TimeRange {
            lower_ms: usage
                .sent_ms
                .saturating_sub(self.policy.server_uncertainty_ms),
            upper_ms: usage
                .received_ms
                .checked_add(self.policy.server_uncertainty_ms)
                .ok_or("official usage time overflow")?,
        };
        let used = usage
            .counters
            .into_iter()
            .filter(|(key, _)| {
                engine
                    .state()
                    .requests
                    .budget
                    .limits
                    .get(key)
                    .map(|limit| limit.window_ms)
                    == crate::rest::counter_window_ms(key)
            })
            .collect::<std::collections::BTreeMap<_, _>>();
        if !used.is_empty() {
            engine.apply(Event::RequestObserved { time, used })?;
        }
        Ok(())
    }
}
struct ObservedUsage {
    sent_ms: u64,
    received_ms: u64,
    counters: std::collections::BTreeMap<String, u64>,
}
/// Persist the original response before any canonical event refers to it.
/// This and the next authorization share the same single-writer FIFO.
fn persist_official_completion(
    journal: &EvidenceLog,
    public: &mut PublicRequests,
    engine: &mut Engine,
    record: &Record,
    wall_ms: u64,
    minimum_request_ns: u64,
) -> Result<()> {
    journal.input(record, false)?;
    let authority = record.validate_authority()?;
    if authority.request_started_ns >= minimum_request_ns {
        if let Some((sent_ms, received_ms)) = record.payload["sent_ms"]
            .as_u64()
            .zip(record.wall_time_ns.map(|ns| ns / 1_000_000))
        {
            if sent_ms <= received_ms {
                public.observe(
                    engine,
                    ObservedUsage {
                        sent_ms,
                        received_ms,
                        counters: authority.counters.clone(),
                    },
                )?;
            }
        }
    }
    if let Some(id) = authority.service_id {
        let response = crate::rest::Response {
            complete: authority.error.is_none(),
            status: authority.status.unwrap_or(0),
            body: record
                .raw
                .as_deref()
                .unwrap_or_default()
                .as_bytes()
                .to_vec(),
            retry_after_seconds: authority.retry_after_seconds,
            counters: Default::default(),
        };
        let throttle = response.throttle();
        let status = throttle
            .as_ref()
            .map(|value| if value.ban { 418 } else { 429 })
            .or(authority.status);
        let retry = throttle
            .as_ref()
            .and_then(|value| value.retry_after_ms.map(|ms| ms.saturating_add(999) / 1000));
        let evidence = if authority.error.is_none() {
            authority.raw_evidence_hash.clone()
        } else {
            None
        };
        public.finish(engine, id, evidence, status, retry, wall_ms)?;
    }
    Ok(())
}
fn apply_official_record(
    config: &ConfigFile,
    session: &mut Session,
    engine: &mut Engine,
    record: &Record,
    now_ns: u64,
    minimum_request_ns: u64,
) -> Result<()> {
    let authority = match record.validate_authority() {
        Ok(authority) => authority,
        Err(reason) => {
            let endpoint = match record.kind.as_str() {
                "exchange_rules" => Some("/fapi/v1/exchangeInfo"),
                "server_time" => Some("/fapi/v1/time"),
                "official_unavailable" => record
                    .authority
                    .as_ref()
                    .map(|a| a.endpoint.as_str())
                    .filter(|endpoint| {
                        matches!(*endpoint, "/fapi/v1/exchangeInfo" | "/fapi/v1/time")
                    }),
                _ => None,
            };
            if let Some(endpoint) = endpoint {
                engine.apply(Event::AuthorityUnavailable {
                    endpoint: endpoint.into(),
                    reason: reason.clone(),
                    now_ns,
                })?;
            } else {
                engine.apply(Event::Trip {
                    reason: "official_evidence_invalid".into(),
                })?;
            }
            return Err(reason);
        }
    };
    if authority.request_started_ns < minimum_request_ns {
        return Err("official response predates the latest clock discontinuity".into());
    }
    let applied = (|| -> Result<()> {
        let uncertainty = config
            .public_requests
            .as_ref()
            .map(|p| p.server_uncertainty_ms)
            .or_else(|| config.execution.as_ref().map(|p| p.server_uncertainty_ms))
            .ok_or("official request accounting policy absent")?;
        if authority.status.is_some() {
            let received_ms = record
                .wall_time_ns
                .ok_or("official response wall time absent")?
                / 1_000_000;
            let sent_ms = record.payload["sent_ms"]
                .as_u64()
                .ok_or("official request wall time absent")?;
            if sent_ms > received_ms {
                return Err("official request wall time reversed".into());
            }
            // Counters and HTTP/API-code throttles are reliably submitted to the
            // canonical broker before this record and the next authorization.
        }
        if let Some(reason) = &authority.error {
            engine.apply(Event::AuthorityUnavailable {
                endpoint: authority.endpoint.clone(),
                reason: reason.clone(),
                now_ns,
            })?;
            return Ok(());
        }
        let raw = record
            .raw
            .as_ref()
            .ok_or("official raw response absent")?
            .as_bytes();
        let offset = if authority.endpoint == "/fapi/v1/time" {
            let sent = record.payload["sent_ms"]
                .as_u64()
                .ok_or("clock request time absent")?;
            let received = record.payload["received_ms"]
                .as_u64()
                .ok_or("clock receipt time absent")?;
            let offset = crate::rest::binance_clock_offset(sent, received, raw)?;
            crate::rest::check_binance_clock(offset, uncertainty)?;
            Some(offset)
        } else {
            None
        };
        session.official_at_with_validity(
            engine,
            &authority.endpoint,
            raw,
            record.receive_ns,
            record.wall_time_ns,
            offset,
            authority.valid_until_ns,
        )?;
        Ok(())
    })();
    if let Err(reason) = &applied {
        engine.apply(Event::AuthorityUnavailable {
            endpoint: authority.endpoint.clone(),
            reason: reason.clone(),
            now_ns,
        })?;
    }
    applied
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
fn absolute_clock_base(previous_ns: u64, wall_time_ns: u64) -> Result<u64> {
    if wall_time_ns == 0 {
        return Err("absolute economic clock is unavailable".into());
    }
    Ok(wall_time_ns.max(
        previous_ns
            .checked_add(1)
            .ok_or("economic clock overflow")?,
    ))
}

#[cfg(test)]
mod absolute_clock_tests {
    use super::absolute_clock_base;

    #[test]
    fn restart_counts_downtime_without_rebasing_the_authorized_terminal_time() {
        let previous = 1_800_000_000_000_000_000u64;
        let terminal = previous + 2_000_000_000;
        let after_downtime = previous + 3_000_000_000;
        assert!(absolute_clock_base(previous, after_downtime).unwrap() > terminal);
        assert_eq!(
            absolute_clock_base(previous, previous - 1).unwrap(),
            previous + 1
        );
        assert!(absolute_clock_base(previous, 0).is_err());
        assert!(absolute_clock_base(u64::MAX, previous).is_err());
    }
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
/// 10 MiB), plus each queued record's raw frame, about 26 MiB when full.
pub const DEFAULT_QUEUE_CAPACITY: usize = 65_536;
/// Upper bound of one preallocated ingress queue slot (pinned by a test).
pub const INGRESS_SLOT_BYTES: usize = 152;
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
        .saturating_add(recovery.maximum_cycle_ms.saturating_mul(2))
        .saturating_add(ping)
        .saturating_add(admission.saturating_mul(2));
    if needed >= ttl {
        return Err(format!(
            "execution.recovery.health_ttl_ms ({ttl}) must exceed recovery.refresh_ms ({}) + \
             2 × recovery.maximum_cycle_ms ({}) + ping_interval_ms ({ping}) + 2 × \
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
        // Startup checks the configured ceiling; a fresh exchangeInfo response
        // independently validates it against current venue capacities.
        let pools = crate::binance_request_load::pools_from_limits(&core.requests.budget.limits)?;
        crate::binance_request_load::check(&config.binding, recovery, interval, &pools)?;
    }
    // (what, queries each, period): the cycles that start at most once per
    // period.
    let binding = &config.binding;
    let full = crate::auto_recovery::full_queries_without_commission(binding);
    let commission = u64::from(crate::auto_recovery::reads_commission(binding));
    use crate::binance_request_load::{Work, work_cost_with_floor};
    let cycles: Vec<(&str, u64, u64, Vec<Work>)> = match &recovery.light {
        None => vec![(
            "recovery cycles",
            full + commission,
            recovery.refresh_ms,
            if commission > 0 {
                vec![Work::Full, Work::Commission]
            } else {
                vec![Work::Full]
            },
        )],
        Some(light) => vec![
            (
                "light refreshes",
                crate::auto_recovery::LIGHT_QUERIES_PER_REFRESH,
                recovery.refresh_ms,
                vec![Work::Light],
            ),
            ("full cycles", full, light.full_spacing_ms, vec![Work::Full]),
            (
                "commission reads",
                commission,
                light.commission_refresh_ms,
                if commission > 0 {
                    vec![Work::Commission]
                } else {
                    Vec::new()
                },
            ),
        ],
    };
    let query_costs = core
        .requests
        .command_costs
        .get("query")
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
        for (what, queries, period, work) in &cycles {
            let count = (limit.window_ms / period.max(&1)).saturating_add(1);
            let each = if dimension.starts_with("x-mbx-used-weight-") {
                work.iter()
                    .try_fold(0u64, |sum, work| {
                        sum.checked_add(work_cost_with_floor(*work, query))
                    })
                    .ok_or("recovery weight overflow")?
            } else {
                query
                    .checked_mul(*queries)
                    .ok_or("recovery request cost overflow")?
            };
            let cost = each
                .checked_mul(count)
                .ok_or("recovery cycle cost overflow")?;
            reads = reads.saturating_add(cost);
            parts.push(format!(
                "{count} {what} of at least {queries} queries ({cost})"
            ));
        }
        let renewals = (limit.window_ms / interval.max(1)).saturating_add(1);
        let mut deadman_each = deadman_costs.get(dimension).copied().unwrap_or(0);
        if dimension.starts_with("x-mbx-used-weight-") {
            deadman_each = work_cost_with_floor(Work::Deadman, deadman_each);
        }
        let deadman = deadman_each
            .checked_mul(renewals)
            .ok_or("deadman cost overflow")?;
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
    pub decision_shadow_no_send: bool,
    pub compute_deadlines: u64,
    /// Maximum receive-to-apply lag sampled on admitted ingress.
    pub maximum_ingress_lag_ns: u64,
    pub peak_rss_bytes: Option<u64>,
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
    /// `ModelConfigured <artifact hash>`, `ModelUnavailable: <why>` or
    /// `ModelFault: <why>` at exit.
    pub model: String,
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
        if let Some(policy) = self.official_rules {
            policy.validate(self.timeout_ms)?;
        }
        if self.execution.is_none() {
            self.official_rules
                .ok_or("public run requires explicit official_rules policy")?;
            let policy = self
                .public_requests
                .as_ref()
                .ok_or("public run requires explicit public_requests policy")?;
            if policy.server_uncertainty_ms == 0
                || policy.bootstrap.transport_drain_ms < self.timeout_ms
            {
                return Err("public request uncertainty must be positive and bootstrap drain must cover request timeout".into());
            }
            let scopes: std::collections::BTreeSet<_> =
                policy.bootstrap.exclusive_scopes.iter().cloned().collect();
            if scopes.len() != policy.bootstrap.exclusive_scopes.len()
                || scopes != self.core.requests.budget.limits.keys().cloned().collect()
            {
                return Err(
                    "public bootstrap requires exclusive ownership of every request scope".into(),
                );
            }
            for kind in [
                mm_core::service::Kind::QueryWeighted { weight: 1 },
                mm_core::service::Kind::WsConnect,
                mm_core::service::Kind::WsMessage,
                mm_core::service::Kind::PublicRead,
            ] {
                kind.costs(&self.core.requests)?;
            }
        }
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
    public_authorities: bool,
}
/// Builds the driver's link for a binding, REST timeout and body bound.
type LinkFactory = dyn Fn(&Binding, Duration, usize) -> Result<crate::driver::Link>;
impl VenueIo {
    pub(crate) fn production() -> Self {
        Self {
            public_authorities: true,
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
    #[cfg(test)]
    fn scripted() -> Self {
        let mut io = Self::production();
        io.public_authorities = false;
        io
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
        VenueIo::scripted(),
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
    let watchdog_configuration_hash = crate::watchdog::configuration_hash(&config)?;
    if decision_shadow
        && (config.private || config.execution.is_some() || config.control_socket.is_some())
    {
        return Err(
            "Decision Shadow requires private=false and no execution or control socket".into(),
        );
    }
    if decision_shadow && config.runlog.is_none() {
        return Err("Shadow requires a runlog: it is the only candidate/model trace".into());
    }
    // A resumed WAL's deployment binding is part of its persisted identity.
    // Inspect it read-only before recovery can repair a torn tail, quarantine
    // checkpoint files, append Restart, create evidence WALs, or arm egress.
    if resume {
        let state = Engine::inspect_state(
            &config.core_wal,
            config.maximum_record_bytes,
            config.wal_tail_policy,
        )?;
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
    let shadow_release = config.model_release.as_ref().filter(|_| decision_shadow);
    let shadow_exit_identity = shadow_release
        .and_then(|release| release.artifact.approved_exit_policy_identity().ok());
    let origin = Instant::now();
    // The economic deadline is absolute Unix time. Restart must count the
    // wall interval spent stopped, while a regressed wall cannot rewind WAL.
    let startup_wall_ns = wall();
    let base_ns = absolute_clock_base(engine.state().clock_ns, startup_wall_ns)?;
    if config
        .execution
        .as_ref()
        .is_some_and(|e| !config.private || (!e.emergency_only && config.model_release.is_none()))
    {
        return Err("execution requires private evidence and a fixed model release".into());
    }
    // Shadow without a release is public read-only collection: the model
    // is reported unavailable, never replaced by another decision path.
    let model_status = match &config.model_release {
        Some(release) => format!(
            "ModelConfigured {}; readiness requires current facts and action certificates",
            release.artifact_hash
        ),
        None => "ModelUnavailable: no ModelRelease configured".to_string(),
    };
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
    // A failed configured logger must not look like healthy disabled logging.
    // Funded execution needs durable incident evidence; retain the driver so
    // cancellation/reconciliation can still protect existing venue exposure.
    if runlog_guard.is_none() && (config.runlog.is_some() || config.execution.is_some()) {
        engine.apply(Event::Trip {
            reason: "incident_evidence_unavailable".into(),
        })?;
    }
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
    // Fills are the ledger's cumulative trades: start from those already
    // booked, so a window never reports historical trades as new.
    let mut last_counts = crate::runlog::Rates {
        fills: engine.state().ledger.trade_count() as u64,
        ..Default::default()
    };
    let mut latency = crate::runlog::Latency::new(
        config
            .runlog
            .as_ref()
            .map_or(u64::MAX, |r| r.latency_window_ms),
    );
    watch.observe(&runlog, engine.state(), base_ns);
    alert_watch.observe(&alerts, engine.state());
    // Read-only status for operators (final design §15.7): a Core snapshot
    // written atomically at most once a second; readers never touch the
    // process or its control socket.
    let status_path = state_dir(&config).join("status.json");
    let mut status_written: Option<Instant> = None;
    // Own-order learning evidence (final design §9.2): its own durable store.
    let learning_dir = state_dir(&config).join("learning");
    let opened = crate::learning_store::Store::open(learning_dir, base_ns);
    let mut learning_failure = opened.as_ref().err().cloned();
    let mut learning = opened.ok();
    if let Some(store) = &mut learning {
        let from = store.durable_watermark();
        let mut through = from.clone();
        let recovered = engine.recover_learning(
            from.as_ref().map(|w| (w.sequence, w.chain_hash.as_str())),
            store.pending(),
            |records, sequence, chain_hash| {
                let next = crate::learning_store::CoreWatermark {
                    sequence,
                    chain_hash: chain_hash.into(),
                };
                store.append_through(records, through.as_ref(), &next)?;
                through = Some(next);
                Ok(())
            },
        );
        if let Err(reason) = recovered {
            learning_failure = Some(reason);
        } else {
            engine.restore_markouts(store.pending());
        }
    }
    if let Some(reason) = &learning_failure {
        engine.apply(Event::Trip {
            reason: mm_core::engine::LEARNING_EVIDENCE_HALT.into(),
        })?;
        runlog.emit(
            Log::new(Category::Process, Reason::RunlogDropped)
                .detail(&format!("learning WAL recovery unavailable: {reason}")),
        );
    }
    let mut learning_reported = 0u64;
    if decision_shadow && config.model_release.is_none() {
        runlog.emit(
            Log::new(Category::Model, Reason::GateBlockedModelUnavailable)
                .detail("ModelUnavailable: shadow has no ModelRelease; public read-only collection, no candidates"),
        );
        eprintln!("shadow: {model_status}; public read-only collection");
    }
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
    // Shared status snapshot: the main loop publishes into it, the status
    // socket server only reads. Never touches Engine from the status path.
    let status_shared = Arc::new(Mutex::new(None::<crate::status_server::PublishedSnapshot>));
    let status_socket = config
        .status_socket
        .as_ref()
        .map(|p| crate::status_server::StatusServer::bind(p, status_shared.clone()))
        .transpose()?;
    let status_stop = Arc::new(AtomicBool::new(false));
    let _status_worker = status_socket
        .map(|s| crate::status_server::spawn_worker(s, status_stop.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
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
        driver.require_watchdog(watchdog_configuration_hash, &config.binding)?;
        driver.set_runlog(runlog.clone());
    }
    // Clock measurement is a budgeted, durable driver operation. Observe
    // a stop before connecting streams or beginning that bootstrap.
    startup_interrupted |= startup_stop();
    let mut public_requests = if config.execution.is_none() && io.public_authorities {
        Some(PublicRequests::new(
            &mut engine,
            config
                .public_requests
                .as_ref()
                .ok_or("public request policy missing")?,
            config.timeout_ms,
            origin,
            base_ns,
            wall() / 1_000_000,
        )?)
    } else {
        None
    };
    let gate = Arc::new(AtomicBool::new(
        config.execution.is_none() && public_requests.is_none(),
    ));
    let (budget_tx, budget_rx) = mpsc::sync_channel(config.maximum_batch_records);
    let broker = if config.execution.is_some() || public_requests.is_some() {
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
    if public_requests.is_some() && !startup_interrupted {
        let options = stream::OfficialOptions {
            broker: broker.clone().ok_or("public authority broker missing")?,
            venue: config.binding.venue,
            environment: config.binding.environment,
            symbol: config.binding.contract.identity.instrument.clone(),
            timeout_ms: config.timeout_ms,
            maximum_bytes: config.maximum_record_bytes,
            duration,
            origin,
            base_ns,
            stop: stop.clone(),
            policy: config.official_rules,
        };
        let tx = tx.clone();
        workers.push(std::thread::spawn(move || {
            let result = stream::run_official(options);
            if let Err(reason) = result {
                let _ = tx.send(Err((false, reason)));
            }
        }));
    }
    // Receive stamps read by the public and private stream workers and not
    // yet handed to this thread (see `stream::Options::inflight`).
    let inflight = [
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
    ];
    for private in [false, true] {
        startup_interrupted |= startup_stop();
        if (private && !config.private) || startup_interrupted {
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
            overload: if private {
                overload_private.clone()
            } else {
                overload_public.clone()
            },
            stop: stop.clone(),
            tuning: config.stream_tuning(),
            inflight: Some(inflight[usize::from(private)].clone()),
        };
        let overload = options.overload.clone();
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
                        if matches!(r.kind.as_str(), "public" | "private") && r.raw.is_some() {
                            r.payload = serde_json::Value::Null;
                        }
                        let connection = r.connection;
                        let disconnect = r.kind.ends_with("disconnect");
                        match tx.try_send(Ok(r)) {
                            Ok(()) => Ok(()),
                            Err(mpsc::TrySendError::Full(_)) => {
                                // The service learns of the lost records from
                                // this flag, ahead of the queued backlog.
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
                let _ = tx.send(Err((private, reason)));
            }
        }));
    }
    drop(tx);
    let mut records = 0u64;
    let mut maximum_ingress_lag_ns = 0u64;
    let mut learning_flushed: Option<Instant> = None;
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
    // Anchor the first turn to the same wall sample as the reactor epoch.
    clock.turn(0, startup_wall_ns);
    let mut clock_jumps = 0u64;
    let mut authority_minimum_request_ns = base_ns;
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
            // A pending socket write must not race this turn's facts/control.
            // A write already past the atomic start boundary remains in flight.
            if let Some(driver) = &mut driver {
                driver.invalidate_pending();
            }
            if runlog.persistence_errors() > 0
                && !engine
                    .state()
                    .halted
                    .contains("incident_evidence_unavailable")
            {
                engine.apply(Event::Trip {
                    reason: "incident_evidence_unavailable".into(),
                })?;
            }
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
                authority_minimum_request_ns =
                    base_ns.checked_add(mono).ok_or("clock reset overflow")?;
                gate.store(false, Ordering::Relaxed);
                if let Some(public) = &mut public_requests {
                    public.reset();
                }
                for endpoint in ["/fapi/v1/exchangeInfo", "/fapi/v1/time"] {
                    engine.apply(Event::AuthorityUnavailable {
                        endpoint: endpoint.into(),
                        reason: CLOCK_JUMP.into(),
                        now_ns: authority_minimum_request_ns,
                    })?;
                }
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
                    driver.reset_clock_epoch(&mut engine)?;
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
                        crate::broker::Message::Official(_) => {
                            return Err("official public worker routed to private driver".into());
                        }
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
                } else if let Some(public) = &mut public_requests {
                    match message {
                        crate::broker::Message::Official(record) => {
                            if record.venue != config.binding.venue
                                || record.environment != config.binding.environment
                                || record.symbol != config.binding.contract.identity.instrument
                            {
                                return Err("foreign official response identity".into());
                            }
                            persist_official_completion(
                                &journal,
                                public,
                                &mut engine,
                                &record,
                                wall() / 1_000_000,
                                authority_minimum_request_ns,
                            )?;
                            records = records.checked_add(1).ok_or("record count overflow")?;
                            let now = base_ns
                                .checked_add(
                                    u64::try_from(origin.elapsed().as_nanos())
                                        .map_err(|_| "service clock overflow")?,
                                )
                                .ok_or("service clock overflow")?;
                            if let Err(reason) = apply_official_record(
                                &config,
                                &mut session,
                                &mut engine,
                                &record,
                                now,
                                authority_minimum_request_ns,
                            ) {
                                failures = failures.saturating_add(1);
                                append_fault(
                                    &journal,
                                    &alerts,
                                    Evidence::Fault {
                                        private: false,
                                        reason,
                                    },
                                )?;
                            }
                        }

                        crate::broker::Message::Authorize { kind, reply } => {
                            let result = public.admit(&mut engine, kind, wall() / 1_000_000);
                            if let Err(sent) = reply.send(result)
                                && let Ok(ticket) = sent.0
                            {
                                public.finish(
                                    &mut engine,
                                    ticket.id,
                                    None,
                                    None,
                                    None,
                                    wall() / 1_000_000,
                                )?;
                            }
                        }
                        crate::broker::Message::Complete {
                            id,
                            evidence,
                            status,
                            retry_after,
                        } => {
                            public.finish(
                                &mut engine,
                                id,
                                evidence,
                                status,
                                retry_after,
                                wall() / 1_000_000,
                            )?;
                        }
                    }
                }
            }
            if let Some(public) = &mut public_requests {
                gate.store(
                    public.tick(&mut engine, wall() / 1_000_000)?,
                    Ordering::Relaxed,
                );
            }
            let now = base_ns
                .checked_add(
                    u64::try_from(origin.elapsed().as_nanos())
                        .map_err(|_| "service clock overflow")?,
                )
                .ok_or("service clock overflow")?;
            if let Some(control) = &control
                && control.poll(&mut engine, &mut session, now)?
                && let Some(driver) = &mut driver
            {
                driver.invalidate_pending();
            }
            // Publish the latest core status snapshot for the read-only status
            // socket. This only reads committed state and writes to the shared
            // publish unit; it never touches Engine, so it cannot block the hot
            // path. The control socket read timeout was shortened to 10 ms so
            // a local status viewer cannot hold up market processing.
            crate::status_server::publish(&status_shared, now, || {
                mm_core::status::snapshot(&engine.state(), now)
            });
            // Drain a bounded batch of ingress records per turn. The batch is
            // bounded by maximum_batch_records so a continuously full queue cannot starve
            // the safety/lease driver tick: the driver runs every loop iteration,
            // not only when the ingress queue is empty.
            let mut drained = 0usize;
            // A due checkpoint ends the batch early, so checkpoints follow
            // the record count however the ingress is batched.
            let mut checkpoint_cut = false;
            // A batch is also bounded in time: the turn's clock sample, the
            // driver tick and the deadlines must not wait for a full batch of
            // slow records, and a long drain would read as a stalled process.
            let draining = Instant::now();
            let mut drain_cut = false;
            while drained < config.maximum_batch_records {
                if engine.checkpoint_due() {
                    checkpoint_cut = true;
                    break;
                }
                if drained > 0 && draining.elapsed() >= MAXIMUM_DRAIN {
                    drain_cut = true;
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
                    && record.authority.is_none()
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
                    && !record.kind.starts_with("private")
                    && record.authority.is_none()
                    && shed_public.is_some_and(|shed| record.connection <= shed)
                {
                    dropped = dropped.saturating_add(1);
                    overload_dropped = overload_dropped.saturating_add(1);
                    continue;
                }
                // A successor's record: the shed backlog is behind it.
                if let Ok(record) = &received
                    && !record.kind.starts_with("private")
                    && record.authority.is_none()
                {
                    note_overload(&runlog, &mut overload_pending, overload_dropped);
                }
                // A core WAL at its safety reserve can no longer record public
                // observations: stop them for this run, before one is refused.
                // Resubscribing cannot help, and journaling unusable records
                // would spend the evidence budget private records need.
                if let Ok(record) = &received
                    && !record.kind.starts_with("private")
                    && record.authority.is_none()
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
                        if record.venue != config.binding.venue
                            || record.environment != config.binding.environment
                            || record.symbol != config.binding.contract.identity.instrument
                        {
                            return Err("foreign stream record identity".into());
                        }
                        let appended = Instant::now();
                        // Only public observations wait for the group commit;
                        // private and control records stay durable at once.
                        journal.input(&record, group.is_some() && record.kind == "public")?;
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
                        let ingress_lag = now.saturating_sub(record.receive_ns);
                        maximum_ingress_lag_ns = maximum_ingress_lag_ns.max(ingress_lag);
                        latency.record(Stage::IngressLag, ingress_lag);
                        crate::stage_marks::begin_if_idle(ingress_lag);
                        // A public backlog past the bound is an overload: shed
                        // on the next record, as a full queue would be.
                        if !record.kind.starts_with("private")
                            && record.authority.is_none()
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
                            "private_disconnect" => session.disconnect(&mut engine, true),
                            "exchange_rules" | "server_time" | "official_unavailable" => {
                                apply_official_record(
                                    &config,
                                    &mut session,
                                    &mut engine,
                                    &record,
                                    now,
                                    authority_minimum_request_ns,
                                )
                            }
                            "public" => {
                                if let Some(raw) = raw {
                                    session
                                        .public_provenance_at(
                                            &mut engine,
                                            raw,
                                            record.receive_ns,
                                            now,
                                            Some(record.connection),
                                            record.wall_time_ns,
                                        )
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
                                        .private_provenance_at(
                                            &mut engine,
                                            raw,
                                            record.receive_ns,
                                            now,
                                            record.wall_time_ns,
                                            Some(record.connection),
                                        )
                                        .map(|_| ())
                                } else {
                                    Err("private raw evidence missing".into())
                                }
                            }
                            _ => Err("unknown stream record kind".into()),
                        };
                        latency.record_since(Stage::SessionApply, applying);
                        if matches!(record.kind.as_str(), "public" | "public_heartbeat")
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
            // socket or the next turn can act on it.
            latency.record_batch(drained);
            {
                // Separated operational rates (#111), as deltas of the
                // cumulative counters since the last turn.
                let (decisions, proposals) = session.decisions();
                let now_counts = crate::runlog::Rates {
                    events: drained as u64,
                    decisions,
                    proposals,
                    compute_deadlines: session.compute_deadlines(),
                    sends: engine.taken_commands(),
                    fills: engine.state().ledger.trade_count() as u64,
                };
                latency.record_rates(crate::runlog::Rates {
                    events: now_counts.events,
                    decisions: now_counts.decisions.saturating_sub(last_counts.decisions),
                    proposals: now_counts.proposals.saturating_sub(last_counts.proposals),
                    compute_deadlines: now_counts
                        .compute_deadlines
                        .saturating_sub(last_counts.compute_deadlines),
                    sends: now_counts.sends.saturating_sub(last_counts.sends),
                    fills: now_counts.fills.saturating_sub(last_counts.fills),
                });
                last_counts = now_counts;
            }
            let committing = Instant::now();
            commit(&journal, &mut engine)?;
            latency.record_since(Stage::WalCommit, committing);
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
                // Retiring a WAL segment must not erase unexported evidence.
                let checkpoint =
                    flush_learning(&mut engine, &mut learning, &mut learning_failure, true)
                        .and_then(|_| engine.checkpoint());
                if learning_failure.is_some() {
                    if let Some(driver) = &mut driver {
                        driver.invalidate_pending();
                    }
                    if !engine
                        .state()
                        .halted
                        .contains(mm_core::engine::LEARNING_EVIDENCE_HALT)
                    {
                        engine.apply(Event::Trip {
                            reason: mm_core::engine::LEARNING_EVIDENCE_HALT.into(),
                        })?;
                    }
                }
                match checkpoint {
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
            let no_backlog =
                drained < config.maximum_batch_records && !checkpoint_cut && !drain_cut;
            if no_backlog
                && shutdown_deadline.is_none()
                && !config.execution.as_ref().is_some_and(|e| e.emergency_only)
            {
                // Never claim silence at or after a frame a worker has
                // stamped but not yet handed over: it would then arrive with
                // a receipt time before the advanced posterior.
                let ceiling = inflight
                    .iter()
                    .map(|f| f.load(Ordering::SeqCst))
                    .filter(|stamp| *stamp > 0)
                    .min()
                    .map_or(now, |stamp| now.min(stamp - 1));
                // A frame handed over after this turn's drain is no longer
                // in flight but not yet seen: its stamp can precede `now`.
                // The stamps were read first, so a frame is either still in
                // flight there or already in the queue here.
                if buffered.is_none()
                    && let Ok(record) = rx.try_recv()
                {
                    buffered = Some(record);
                }
                if buffered.is_none() && ceiling >= engine.state().clock_ns {
                    session.tick_model(&mut engine, ceiling)?;
                    if let Some(driver) = &mut driver {
                        driver.prepare_timed_disposal(&mut engine, ceiling)?;
                    }
                }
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
            // The turn's full-chain marks (§12.3), receive → each stage.
            for (mark, ns) in crate::stage_marks::finish() {
                latency.record(Stage::of_mark(mark), ns);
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
            if let Some(proposal) = session.take_shadow_proposal() {
                let choice = format!("{:?}", proposal.decision.choice);
                let release = shadow_release.filter(|release| release.artifact_hash == proposal.artifact_hash);
                let kernel_version = release.map(|release| release.joint_kernel_version.as_str());
                let likelihood = engine.state().continuous_likelihood.as_ref().filter(|record| {
                    proposal.engine_sequence == engine.state().sequence
                        && kernel_version.is_some()
                        && record.operator_error.kernel_version.as_deref() == kernel_version
                });
                let diagnostic = serde_json::json!({
                    "artifact_hash": proposal.artifact_hash,
                    "joint_kernel_version": kernel_version,
                    "exit_policy_identity": release.and(shadow_exit_identity.as_deref()),
                    "terminal_model_time": release.and_then(|release| release.artifact.value_terminal_time().ok()),
                    "joint_solution_hash": proposal.joint_solution_hash,
                    "engine_sequence": proposal.engine_sequence,
                    "information_sequence": proposal.information_sequence,
                    "account_version": proposal.account_version,
                    "evaluated_ns": proposal.now_ns,
                    "expires_ns": proposal.expires_ns,
                    "choice": choice,
                    "value": proposal.decision.value,
                    "continuation_value": proposal.decision.continuation_value,
                    "advantage": proposal.decision.advantage,
                    "epsilon_a": proposal.decision.epsilon_a,
                    "residual": proposal.decision.residual,
                    "candidate_plan": proposal.plan,
                    "unidentified": proposal.decision.unidentified,
                    "error_report": proposal.decision.error_report,
                    "readiness": proposal.readiness,
                    "joint_operator_error": likelihood.map(|r| &r.operator_error),
                    "joint_support_projection": likelihood.and_then(|r| r.support_projection),
                    "send_authorized": false,
                });
                runlog.emit(
                    Log::new(Category::Model, Reason::DecisionShadowEvaluated)
                        .wal_seq(engine.state().sequence)
                        .hash(&proposal.artifact_hash)
                        .detail("no-send QVI candidate")
                        .diagnostic(diagnostic),
                );
            }
            alert_watch.observe(&alerts, engine.state());
            latency.record_fsyncs(engine.journal_fsyncs(), journal.with(|j| Ok(j.fsyncs()))?);
            latency.flush_if_due(&runlog);
            if status_written.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                status_written = Some(Instant::now());
                let _ = write_status(&status_path, engine.state());
            }
            // Learning evidence is published in groups: one publication is
            // three fsyncs on this thread (records, index, directory), and
            // the Core WAL already holds every record durably. A checkpoint
            // and the stop still publish through the head before they act.
            if learning_flushed.is_none_or(|t| t.elapsed() >= LEARNING_GROUP_COMMIT) {
                learning_flushed = Some(Instant::now());
                // The failure latches; report it once, not every loop turn.
                let already_failed = learning_failure.is_some();
                if let Err(reason) =
                    flush_learning(&mut engine, &mut learning, &mut learning_failure, false)
                    && !already_failed
                {
                    if let Some(driver) = &mut driver {
                        driver.invalidate_pending();
                    }
                    if !engine
                        .state()
                        .halted
                        .contains(mm_core::engine::LEARNING_EVIDENCE_HALT)
                    {
                        engine.apply(Event::Trip {
                            reason: mm_core::engine::LEARNING_EVIDENCE_HALT.into(),
                        })?;
                    }
                    runlog.emit(
                        crate::runlog::Event::new(
                            crate::runlog::Category::Process,
                            crate::runlog::Reason::RunlogDropped,
                        )
                        .detail(&format!("learning evidence store: {reason}")),
                    );
                }
                let learning_dropped = learning.as_ref().map_or(0, |store| store.dropped);
                if learning_dropped > learning_reported {
                    if let Some(driver) = &mut driver {
                        driver.invalidate_pending();
                    }
                    if !engine
                        .state()
                        .halted
                        .contains(mm_core::engine::LEARNING_EVIDENCE_HALT)
                    {
                        engine.apply(Event::Trip {
                            reason: mm_core::engine::LEARNING_EVIDENCE_HALT.into(),
                        })?;
                    }
                    learning_reported = learning_dropped;
                    runlog.emit(
                        crate::runlog::Event::new(
                            crate::runlog::Category::Process,
                            crate::runlog::Reason::RunlogDropped,
                        )
                        .value("learning_records_dropped", learning_dropped)
                        .detail("learning evidence store at its cap or failing"),
                    );
                }
            }
            if drained == 0 && buffered.is_none() {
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
    // Stop any prepared socket write before the final canonical mutations.
    if let Some(driver) = &mut driver {
        driver.invalidate_pending();
    }
    note_overload(&runlog, &mut overload_pending, overload_dropped);
    stop.store(true, Ordering::Relaxed);
    status_stop.store(true, Ordering::Relaxed);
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
        // Final order state transitions and stop-exit records are evidence too.
        let learning_flushed =
            flush_learning(&mut engine, &mut learning, &mut learning_failure, true);
        if learning_flushed.is_err() {
            clean_shutdown = false;
            if !engine
                .state()
                .halted
                .contains(mm_core::engine::LEARNING_EVIDENCE_HALT)
            {
                engine.apply(Event::Trip {
                    reason: mm_core::engine::LEARNING_EVIDENCE_HALT.into(),
                })?;
            }
        }
        let committed = commit(&journal, &mut engine);
        result?;
        committed?;
        learning_flushed?;
        journal.append(&Evidence::Stopped {
            clean: clean_shutdown,
        })?;
        Ok(Report {
            repaired_tails,
            clean_shutdown,
            decision_shadow_no_send: decision_shadow,
            compute_deadlines: session.compute_deadlines(),
            maximum_ingress_lag_ns,
            peak_rss_bytes: crate::runlog::peak_rss_bytes(),
            records,
            failures,
            shed_records: dropped,
            clock_jumps,
            core_sequence: engine.state().sequence,
            position: engine.state().ledger.position,
            halted: engine.state().halted.iter().cloned().collect(),
            model: match &engine.state().model_fault {
                Some(fault) => format!("ModelFault: {fault}"),
                None => match &engine.state().model_unavailable {
                    Some(reason) => format!("ModelUnavailable: {reason}"),
                    None => model_status.clone(),
                },
            },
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
    if runlog.persistence_errors() > 0 {
        engine.apply(Event::Trip {
            reason: "incident_evidence_unavailable".into(),
        })?;
        commit(&journal, &mut engine)?;
        journal.append(&Evidence::Stopped { clean: false })?;
        return Err(
            "incident evidence persistence failed, including final flush; shutdown is unclean"
                .into(),
        );
    }
    report
}
/// Longest one turn drains ingress before it serves the clock, the driver and
/// the deadlines again.
const MAXIMUM_DRAIN: Duration = Duration::from_millis(50);
/// Longest time learning records wait in the Core outbox before publication.
const LEARNING_GROUP_COMMIT: Duration = Duration::from_millis(250);
/// Publish a complete committed WAL interval or latch an explicit gap.
/// A failed append can be rebuilt from canonical WAL on the next restart;
/// this process must not skip over it by publishing a later watermark.
fn flush_learning(
    engine: &mut Engine,
    store: &mut Option<crate::learning_store::Store>,
    failure: &mut Option<String>,
    must_cover_head: bool,
) -> Result<()> {
    if let Some(reason) = failure.as_ref() {
        return Err(reason.clone());
    }
    let result: Result<()> = (|| {
        if !engine.learning_outbox_complete() {
            return Err("learning outbox incomplete; canonical WAL recovery required".into());
        }
        let store = store.as_mut().ok_or("learning store unavailable")?;
        if !must_cover_head && !engine.has_pending_learning() && store.durable_watermark().is_some()
        {
            return Ok(());
        }
        let (sequence, chain_hash) = engine.learning_watermark()?;
        let through = crate::learning_store::CoreWatermark {
            sequence,
            chain_hash,
        };
        let from = store.durable_watermark();
        if from.as_ref() == Some(&through) {
            return Ok(());
        }
        let records = engine.take_learning();
        store.append_through(&records, from.as_ref(), &through)?;
        Ok(())
    })();
    if let Err(reason) = &result {
        *failure = Some(reason.clone());
    }
    result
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
    // Snapshot delivery and its first buffered delta are separate records.
    // Neither quoting nor declaring a broken connection is justified in between.
    if state.book.invalid.is_none()
        && let Some(cursor) = state.public_sources.get("public/depth")
        && matches!(
            cursor.gap,
            Some(
                mm_core::input::PublicGap::SnapshotAwaitingBridge
                    | mm_core::input::PublicGap::DepthReconstructing
            )
        )
        && state
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .and_then(|ttl| {
                cursor
                    .reconstruction_started_ns
                    .unwrap_or(state.book.receive_ns)
                    .checked_add(ttl)
            })
            .is_some_and(|deadline| receive_ns < deadline)
    {
        return false;
    }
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
/// `status.json`: the kernel's status snapshot, through a temporary file and
/// a rename so a reader never sees half of it. Diagnostic only: a failure
/// changes nothing in the service.
fn write_status(path: &Path, state: &mm_core::engine::State) -> Result<()> {
    let status = mm_core::status::snapshot(state, state.clock_ns)?;
    let bytes = serde_json::to_vec_pretty(&status).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.new");
    std::fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, path).map_err(|e| e.to_string())
}
pub fn state_dir(config: &ConfigFile) -> PathBuf {
    match config.core_wal.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}
/// A model release referenced from the service config by path and hash.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFile {
    pub path: PathBuf,
    /// sha256 of the file's bytes (lower-case hex).
    pub sha256: String,
    /// Byte bound of the file; at most [`MAXIMUM_RELEASE_FILE_BYTES`].
    pub maximum_bytes: u64,
}
/// Largest release file a config may reference.
pub const MAXIMUM_RELEASE_FILE_BYTES: u64 = 256 << 20;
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
    parse_config(&bytes)
}

/// Read the approved input once; identity, permissions and parsing all apply
/// to the same bytes. A launcher check followed by an unchecked reopen is not
/// sufficient because the file can be replaced between the two processes.
pub fn load_approved(
    path: &Path,
    maximum_bytes: usize,
    approved_sha256: &str,
) -> Result<ConfigFile> {
    use std::{
        io::Read,
        os::unix::fs::{MetadataExt, OpenOptionsExt},
    };
    if approved_sha256.len() != 64
        || !approved_sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err("approved config SHA-256 must contain 64 lowercase hex digits".into());
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| format!("approved service config: {e}"))?;
    let before = file.metadata().map_err(|e| e.to_string())?;
    let user = unsafe { libc::geteuid() };
    if !before.is_file()
        || (before.uid() != 0 && before.uid() != user)
        || before.mode() & 0o022 != 0
    {
        return Err("approved service config requires an owner-controlled regular file".into());
    }
    let bound = u64::try_from(maximum_bytes).map_err(|_| "service config bound overflow")?;
    if before.len() > bound {
        return Err("service config exceeds byte bound".into());
    }
    let mut bytes = Vec::new();
    (&file)
        .take(
            bound
                .checked_add(1)
                .ok_or("service config bound overflow")?,
        )
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    let after = file.metadata().map_err(|e| e.to_string())?;
    if bytes.len() as u64 > bound
        || bytes.len() as u64 != before.len()
        || (
            before.len(),
            before.mtime(),
            before.mtime_nsec(),
            before.ctime(),
            before.ctime_nsec(),
        ) != (
            after.len(),
            after.mtime(),
            after.mtime_nsec(),
            after.ctime(),
            after.ctime_nsec(),
        )
    {
        return Err(
            "approved service config changed while being read or exceeds byte bound".into(),
        );
    }
    if crate::hash(&bytes) != approved_sha256 {
        return Err("service config bytes differ from the approved SHA-256".into());
    }
    parse_config(&bytes)
}

fn parse_config(bytes: &[u8]) -> Result<ConfigFile> {
    let mut config: ConfigFile = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if let Some(file) = config.model_release_file.take() {
        if config.model_release.is_some() {
            return Err("model_release and model_release_file are exclusive".into());
        }
        if file.maximum_bytes > MAXIMUM_RELEASE_FILE_BYTES {
            return Err("model release file bound exceeds the largest allowed".into());
        }
        let release = read_bounded_file(&file.path, file.maximum_bytes, "model release file")?;
        if crate::hash(&release) != file.sha256 {
            return Err("model release file does not match its sha256".into());
        }
        let release: mm_core::contracts::ModelRelease =
            serde_json::from_slice(&release).map_err(|e| e.to_string())?;
        release.validate()?;
        config.model_release = Some(release);
    }
    Ok(config)
}

#[cfg(test)]
mod approved_config_tests {
    use super::load_approved;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn approved_identity_is_checked_on_the_exact_bytes_that_are_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let bytes = include_bytes!("../../../tests/fixtures/binance-core-config.json");
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let identity = crate::hash(bytes);
        assert!(load_approved(&path, bytes.len(), &identity).is_ok());
        assert!(load_approved(&path, bytes.len() - 1, &identity).is_err());
        assert!(load_approved(&path, bytes.len(), "bad").is_err());
        std::fs::write(&path, b"changed after launcher authorization").unwrap();
        let error = load_approved(&path, bytes.len(), &identity)
            .err()
            .expect("changed bytes must be rejected");
        assert!(
            error.contains("differ from the approved SHA-256"),
            "{error}"
        );
    }

    #[test]
    fn approved_config_rejects_writable_or_linked_paths_before_use() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let link = dir.path().join("config-link.json");
        let bytes = include_bytes!("../../../tests/fixtures/binance-core-config.json");
        std::fs::write(&path, bytes).unwrap();
        let identity = crate::hash(bytes);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o620)).unwrap();
        assert!(load_approved(&path, bytes.len(), &identity).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        symlink(&path, &link).unwrap();
        assert!(load_approved(&link, bytes.len(), &identity).is_err());
        assert!(load_approved(&path, bytes.len(), &identity).is_ok());
    }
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
    // A funded stop also swept the venue (both cancel-alls confirmed in
    // this stop) and saw no conditional order open after the sweep (§13.2).
    let sweep = &state.venue_sweep;
    let swept = sweep
        .ordinary_ns
        .zip(sweep.algo_ns)
        .is_some_and(|(o, a)| o >= started_ns && a >= started_ns)
        && sweep.open_algo_orders == Some(0)
        && sweep
            .algo_checked_ns
            .zip(sweep.algo_ns)
            .is_some_and(|(checked, swept)| checked >= swept);
    shutdown_is_flat(state)
        && state.ledger.missing_fees() == 0
        && workers_quiescent
        && (!funded
            || (swept
                && state
                    .recovery
                    .as_ref()
                    .is_some_and(|r| r.issues.is_empty() && r.completed_ns >= started_ns)))
}

#[cfg(test)]
mod stop_tests {
    use super::{ConfigFile, Event, Session};
    use mm_core::engine::Engine;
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
                "../../../tests/fixtures/binance-core-config.json"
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
            let mut session = Session::new(config.binding.clone(), &engine).unwrap();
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
            let external_fill = serde_json::json!({
                "e": "ORDER_TRADE_UPDATE",
                "E": 1000,
                "o": {
                    "s": "BTCUSDC", "c": "manual-order", "i": 7001,
                    "S": "BUY", "o": "LIMIT", "f": "GTX", "q": "0.002",
                    "p": "100.0", "ap": "100.0", "x": "TRADE",
                    "X": "PARTIALLY_FILLED", "z": "0.001", "l": "0.001",
                    "L": "100.0", "n": "0.01", "N": "USDC", "T": 1000,
                    "t": 9001, "ps": "BOTH", "rp": "0"
                }
            });
            session
                .private(
                    &mut engine,
                    &serde_json::to_vec(&external_fill).unwrap(),
                    10,
                )
                .unwrap();
            let coverage = crate::reconcile::Coverage {
                started_ns: 10,
                completed_ns: 12,
                private_watermarks: BTreeMap::from([("private/ORDER_TRADE_UPDATE".into(), 1)]),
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
mod public_authority_tests {
    use super::*;

    fn config() -> ConfigFile {
        serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap()
    }

    #[test]
    fn public_budget_waits_for_quiet_then_durably_admits_and_retires_reads() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = config();
        // This check exercises Binance response-header accounting. The
        // generic Core fixture's account dimension is not an official header.
        let limit = config
            .core
            .requests
            .budget
            .limits
            .remove("account")
            .unwrap();
        config
            .core
            .requests
            .budget
            .limits
            .insert("x-mbx-used-weight-1m".into(), limit);
        for costs in config.core.requests.command_costs.values_mut() {
            let cost = costs.remove("account").unwrap();
            costs.insert("x-mbx-used-weight-1m".into(), cost);
        }
        let path = dir.path().join("public.wal");
        let mut engine = Engine::create(&path, config.core.clone(), 1 << 22).unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        let policy = PublicRequestPolicy {
            bootstrap: crate::bootstrap::Policy {
                exclusive_scopes: engine
                    .state()
                    .requests
                    .budget
                    .limits
                    .keys()
                    .cloned()
                    .collect(),
                transport_drain_ms: 10,
            },
            server_uncertainty_ms: 1,
        };
        let initial = 1_700_000_000_000;
        let mut public =
            PublicRequests::new(&mut engine, &policy, 10, Instant::now(), 0, initial).unwrap();
        assert!(!public.refresh(&mut engine, initial).unwrap());
        assert!(
            public
                .admit(
                    &mut engine,
                    mm_core::service::Kind::QueryWeighted { weight: 1 },
                    initial
                )
                .is_err()
        );
        assert!(engine.state().services.is_empty());
        assert!(
            public
                .proof
                .upper_counters
                .iter()
                .all(|counter| counter.used
                    == engine.state().requests.budget.limits[&counter.dimension].capacity)
        );
        let ready = public.proof.not_before_ms + policy.server_uncertainty_ms + 1;
        assert!(public.refresh(&mut engine, ready).unwrap());
        assert!(
            public
                .admit(&mut engine, mm_core::service::Kind::Deadman, ready)
                .is_err()
        );
        let ticket = public
            .admit(
                &mut engine,
                mm_core::service::Kind::QueryWeighted { weight: 1 },
                ready,
            )
            .unwrap();
        assert!(engine.state().services.contains_key(&ticket.id));
        let rows = Journal::read(&path, 1 << 22).unwrap();
        assert!(
            rows.iter()
                .any(|row| row.payload.to_string().contains("ServiceAttempt"))
        );
        let raw_path = dir.path().join("official.raw");
        let evidence = EvidenceLog(Arc::new(Mutex::new(
            Journal::create(&raw_path, 1 << 22).unwrap(),
        )));
        let raw = "official response bytes";
        let record = Record {
            venue: config.binding.venue,
            environment: config.binding.environment,
            symbol: config.binding.contract.identity.instrument.clone(),
            connection: 0,
            receive_ns: 2,
            wall_time_ns: Some(ready * 1_000_000),
            kind: "exchange_rules".into(),
            payload: serde_json::json!({"sent_ms":ready,"received_ms":ready}),
            raw: Some(raw.into()),
            authority: Some(Box::new(stream::AuthorityRecord {
                endpoint: "/fapi/v1/exchangeInfo".into(),
                service_id: Some(ticket.id),
                request_started_ns: 1,
                request_dispatched: true,
                valid_until_ns: None,
                status: Some(200),
                retry_after_seconds: None,
                counters: std::collections::BTreeMap::from([("x-mbx-used-weight-1m".into(), 1)]),
                raw_evidence_hash: Some(crate::hash(raw.as_bytes())),
                error: None,
            })),
        };
        let checked_path = raw_path.clone();
        let expected_hash = crate::hash(raw.as_bytes());
        let barrier_calls = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let barrier_calls_copy = barrier_calls.clone();
        engine.set_journal_barrier(Box::new(move || {
            let persisted = Journal::read(&checked_path, 1 << 22)?;
            if !persisted.iter().any(|row| {
                row.payload["Input"]["authority"]["raw_evidence_hash"].as_str()
                    == Some(expected_hash.as_str())
            }) {
                return Err("official Core mutation preceded durable raw response".into());
            }
            barrier_calls_copy.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }));
        persist_official_completion(&evidence, &mut public, &mut engine, &record, ready, 0)
            .unwrap();
        engine.commit_pending().unwrap();
        assert!(barrier_calls.load(Ordering::Relaxed) > 0);
        assert_eq!(
            engine.state().services[&ticket.id].evidence_hash.as_deref(),
            Some(crate::hash(raw.as_bytes()).as_str())
        );
        engine.set_journal_barrier(Box::new(|| Ok(())));
        let horizon = engine
            .state()
            .requests
            .budget
            .limits
            .values()
            .map(|limit| limit.window_ms)
            .max()
            .unwrap();
        public.refresh(&mut engine, ready + horizon + 100).unwrap();
        assert!(!engine.state().services.contains_key(&ticket.id));
        assert!(engine.state().last_service_id >= ticket.id);
        let before_reset = ready + horizon + 100;
        public.reset();
        assert!(!public.refresh(&mut engine, initial).unwrap());
        assert!(public.bootstrap_pending);
        assert!(!public.refresh(&mut engine, before_reset).unwrap());
        assert!(!public.bootstrap_pending);
        let ready_again = public.proof.not_before_ms + policy.server_uncertainty_ms + 1;
        assert!(public.refresh(&mut engine, ready_again).unwrap());
        let counter = "x-mbx-used-weight-1m";
        let capacity = engine.state().requests.budget.limits[counter].capacity;
        public
            .observe(
                &mut engine,
                ObservedUsage {
                    sent_ms: ready_again,
                    received_ms: ready_again,
                    counters: std::collections::BTreeMap::from([(counter.into(), capacity)]),
                },
            )
            .unwrap();
        assert!(
            public
                .admit(
                    &mut engine,
                    mm_core::service::Kind::QueryWeighted { weight: 1 },
                    ready_again
                )
                .is_err()
        );
    }

    #[test]
    fn typed_time_failure_recovers_on_later_measured_official_response() {
        let dir = tempfile::tempdir().unwrap();
        let config = config();
        let mut engine = Engine::create(
            &dir.path().join("authority.wal"),
            config.core.clone(),
            1 << 22,
        )
        .unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        let mut session = Session::new(config.binding.clone(), &engine).unwrap();
        let mut record = Record {
            venue: config.binding.venue,
            environment: config.binding.environment,
            symbol: config.binding.contract.identity.instrument.clone(),
            connection: 0,
            receive_ns: 10,
            wall_time_ns: Some(100_000_000),
            kind: "official_unavailable".into(),
            payload: serde_json::json!({"sent_ms":100,"received_ms":100}),
            raw: None,
            authority: Some(Box::new(stream::AuthorityRecord {
                endpoint: "/fapi/v1/time".into(),
                service_id: None,
                request_started_ns: 5,
                request_dispatched: false,
                valid_until_ns: None,
                status: None,
                retry_after_seconds: None,
                counters: Default::default(),
                raw_evidence_hash: None,
                error: Some("public request bootstrap pending".into()),
            })),
        };
        apply_official_record(&config, &mut session, &mut engine, &record, 10, 0).unwrap();
        assert!(
            engine
                .state()
                .authority_faults
                .contains_key("/fapi/v1/time")
        );
        record.kind = "server_time".into();
        record.receive_ns = 20;
        let raw = r#"{"serverTime":100}"#;
        record.raw = Some(raw.into());
        let authority = record.authority.as_mut().unwrap();
        authority.request_started_ns = 15;
        authority.request_dispatched = true;
        authority.service_id = Some(1);
        authority.status = Some(200);
        authority.raw_evidence_hash = Some(crate::hash(raw.as_bytes()));
        authority.error = None;
        apply_official_record(&config, &mut session, &mut engine, &record, 20, 0).unwrap();
        assert!(
            !engine
                .state()
                .authority_faults
                .contains_key("/fapi/v1/time")
        );
        assert_eq!(
            engine.state().authority_sources["/fapi/v1/time"].clock_offset_ms,
            Some((0, 0))
        );
        engine
            .apply(Event::AuthorityUnavailable {
                endpoint: "/fapi/v1/time".into(),
                reason: CLOCK_JUMP.into(),
                now_ns: 21,
            })
            .unwrap();
        assert!(
            apply_official_record(&config, &mut session, &mut engine, &record, 22, 21).is_err()
        );
        assert!(
            engine
                .state()
                .authority_faults
                .contains_key("/fapi/v1/time")
        );
        record.receive_ns = 24;
        record.authority.as_mut().unwrap().request_started_ns = 22;
        apply_official_record(&config, &mut session, &mut engine, &record, 24, 21).unwrap();
        record.kind = "official_unavailable".into();
        record.authority.as_mut().unwrap().error = Some("HTTP read failed".into());
        record.payload["sent_ms"] = serde_json::json!(101);
        assert!(
            apply_official_record(&config, &mut session, &mut engine, &record, 25, 21).is_err()
        );
        assert!(
            engine
                .state()
                .authority_faults
                .contains_key("/fapi/v1/time")
        );
        record.kind = "server_time".into();
        record.authority.as_mut().unwrap().error = None;
        record.payload["sent_ms"] = serde_json::json!(100);
        record.receive_ns = 26;
        record.authority.as_mut().unwrap().request_started_ns = 25;
        apply_official_record(&config, &mut session, &mut engine, &record, 26, 21).unwrap();
        record.authority = None;
        assert!(
            apply_official_record(&config, &mut session, &mut engine, &record, 27, 21).is_err()
        );
        assert!(
            engine
                .state()
                .authority_faults
                .contains_key("/fapi/v1/time")
        );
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
            "../../../tests/fixtures/binance-core-config.json"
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
            "../../../tests/fixtures/binance-core-config.json"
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
            include_str!("../../../tests/fixtures/binance-core-config.json"),
            include_str!("../../../tests/fixtures/binance-core-config.json"),
        ] {
            let config: super::ConfigFile = serde_json::from_str(text).unwrap();
            config.validate().unwrap();
            assert!(config.core.safety_policy.health_ttl_ms > config.ping_interval_ms);
        }
    }

    #[test]
    fn an_expired_fee_schedule_or_misnamed_usage_window_refuses_to_start() {
        let load = || -> super::ConfigFile {
            serde_json::from_str(include_str!(
                "../../../tests/fixtures/binance-core-config.json"
            ))
            .unwrap()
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
        let fixture = include_str!("../../../tests/fixtures/binance-core-config.json");
        let template = include_str!("../../../examples/binance-shadow.json");
        for text in [fixture, template] {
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
            assert_eq!(config.queue_capacity, super::DEFAULT_QUEUE_CAPACITY);
        }
        let config: super::ConfigFile = serde_json::from_str(fixture).unwrap();
        config.validate().unwrap();

        // The public-only template is not a runtime config: mm-mkconfig
        // supplies official rules and request costs before runtime validation.
        let shadow: super::ConfigFile = serde_json::from_str(template).unwrap();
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
        // Binance drops a connection without a ping after 60 seconds.
        let mut v = example();
        v["ping_interval_ms"] = 60_001.into();
        v["silence_timeout_ms"] = 180_000.into();
        v["core"]["safety_policy"]["health_ttl_ms"] = 90_000.into();
        refused(v, "ping_interval_ms");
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
    //! A stale ingress lag above the health TTL was taken for a failed book
    //! and reconnected, while a backlog from a replaced connection could tear
    //! down its successor. This exercises the daemon path used by live adapters.
    use crate::stream::{Options, Record};
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };

    const SNAPSHOT: &str =
        r#"{"lastUpdateId":1000,"bids":[["50000.0","1.000"]],"asks":[["50010.0","1.000"]]}"#;
    /// A later sequence than the snapshot: applied on it, a gap.
    const GAP: &str = r#"{"e":"depthUpdate","s":"BTCUSDC","U":2000,"u":2000,"pu":1999,"b":[["50000.0","1.000"]],"a":[],"E":1612269825817,"T":1612269825817}"#;

    fn delta(i: u64) -> String {
        serde_json::json!({"e":"depthUpdate","s":"BTCUSDC","U":999+i,"u":1000+i,"pu":999+i,
            "b":[["50000.0",format!("{}.000",i)]],"a":[],"E":1612269825817u64+i,"T":1612269825817u64+i})
        .to_string()
    }

    type Script = fn(&Options, &mut dyn FnMut(u32, &str, Option<String>, u64)) -> crate::Result<()>;

    #[derive(Debug)]
    struct Scripted(Script);
    impl crate::ExecutionAdapter for Scripted {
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
                    wall_time_ns: None,
                    kind: kind.into(),
                    payload: serde_json::json!({}),
                    raw,
                    authority: None,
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
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        edit(&mut v);
        let t = tempfile::tempdir().unwrap();
        v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("binance".into(), Box::new(Scripted(script)));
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
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = dir.join("stop").to_str().unwrap().into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register("binance".into(), Box::new(Scripted(script)));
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
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
        v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
        v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
        let config: super::ConfigFile = serde_json::from_value(v).unwrap();
        let mut registry = crate::registry::AdapterRegistry::new();
        registry.register(
            "binance".into(),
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
                super::VenueIo::scripted(),
                false,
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
            "../../../tests/fixtures/binance-core-config.json"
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
            registry.register("binance".into(), Box::new(Scripted(script)));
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
            "../../../tests/fixtures/binance-core-config.json"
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
        registry.register("binance".into(), Box::new(Scripted(script)));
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
            registry.register("binance".into(), Box::new(Scripted(script)));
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
            "venue": "binance", "instrument": "BTCUSDC", "account": "synthetic",
            "source": "synthetic test schedule", "version": 3,
            "effective_ms": 1, "expires_ms": expires,
            "maker_fee_millibp": 0, "taker_fee_millibp": 5000,
            "fee_currency": "USDC", "eligible": true, "rounding_scale": 8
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
        registry.register("binance".into(), Box::new(Scripted(script)));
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
            "venue": "binance", "instrument": "BTCUSDC", "account": "synthetic",
            "source": "synthetic test schedule", "version": 3,
            "effective_ms": 1, "expires_ms": wall_ms + 3_600_000,
            "maker_fee_millibp": 0, "taker_fee_millibp": 5000,
            "fee_currency": "USDC", "eligible": true, "rounding_scale": 8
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
        // Reading 1 anchors the reactor epoch. A step from reading 2
        // onward must be detected before the tick uses the new wall time.
        for k in 2..=9u64 {
            let t = tempfile::tempdir().unwrap();
            let config = checkpointed(t.path(), |v| {
                v["core_wal_checkpoint"]["enabled"] = false.into();
                v["binding"]["contract"]["fee_schedule"] = schedule.clone();
                v["core"]["contract"]["fee_schedule"] = schedule.clone();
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
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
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
                    wall_time_ns: None,
                    kind: kind.into(),
                    payload: serde_json::json!({}),
                    raw,
                    authority: None,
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
            "../../../tests/fixtures/binance-core-config.json"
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
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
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
                let example: serde_json::Value = serde_json::from_str(include_str!(
                    "../../../tests/fixtures/binance-core-config.json"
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
mod cooldown_clear_tests {
    //! The offline operator release of a persisted rate-limit cooldown.
    use super::{ConfigFile, clear_request_cooldown};
    use mm_core::engine::{Engine, Event};

    fn config(dir: &std::path::Path) -> ConfigFile {
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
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
        let mut v: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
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
