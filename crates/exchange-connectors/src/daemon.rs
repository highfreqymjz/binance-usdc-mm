//! Single-writer trading service with bounded ingress and durable canonical facts.
//! Runs observation/recovery ingress; it never synthesizes model or account permits.
use crate::{
    Result,
    execution::Binding,
    session::Session,
    stream::{self, Record},
};
use mm_core::{
    engine::{CheckpointPolicy, Config, Engine, Event},
    journal::{GroupCommit, TailPolicy, TornTail},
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

/// Resolve existing path components before comparing independently written
/// learner directories. The final directories need not exist at validation.
fn resolved_state_path(path: &Path) -> Result<PathBuf> {
    use std::path::Component;

    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().map_err(|error| error.to_string())?.join(path)
    };
    let mut resolved = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::RootDir => resolved.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => { resolved.pop(); }
            Component::Normal(name) => {
                resolved.push(name);
                match std::fs::canonicalize(&resolved) {
                    Ok(path) => resolved = path,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        if std::fs::symlink_metadata(&resolved).is_ok() {
                            return Err(format!("state path has an unresolved symlink: {}", resolved.display()));
                        }
                    }
                    Err(error) => return Err(format!("state path {}: {error}", resolved.display())),
                }
            }
            Component::Prefix(_) => return Err("unsupported state path prefix".into()),
        }
    }
    Ok(resolved)
}

/// Decision notes of this turn into the run log: every record and every
/// refusal, with the chosen candidate's score and the review it is held to.
fn emit_decision_notes(runlog: &crate::runlog::RunLog, session: &mut Session, decision_shadow: bool) {
    use crate::runlog::{Category, Event as Log, Reason};
    use serde_json::json;
    for note in session.take_decision_notes() {
        let log = |reason| Log::new(Category::Model, reason).wal_seq(note.wal_sequence).state_sequence(note.sequence);
        if let Some(diagnostic) = &note.request_diagnostic {
            runlog.emit(log(Reason::ShadowRequestEncoded).diagnostic(json!({
                "engine_sequence": note.sequence,
                "now_ns": note.now_ns,
                "elapsed_ns": note.elapsed_ns,
                "diagnostic_only": true,
                "request_diagnostic": diagnostic,
                "trading_sends": crate::rest::TradingSendCounts::default(),
            })));
            continue;
        }
        match &note.record {
            Some(record) => {
                let chosen = record.decision.chosen();
                let baseline = &record.decision.evaluated[record.decision.baseline];
                let diagnostic = json!({
                    "engine_sequence": note.sequence,
                    "now_ns": note.now_ns,
                    "trigger": note.trigger,
                    "elapsed_ns": note.elapsed_ns,
                    "model_sha256": record.decision.model_sha256,
                    "basis_sha256": record.decision.basis_sha256,
                    "choice": record.decision.choice,
                    "chosen": chosen.map(|c| json!({
                        "label": c.candidate.label,
                        "action": c.candidate.kind,
                        "score": c.score,
                        "value": c.value,
                        "elapsed_seconds": c.elapsed_seconds,
                    })),
                    "baseline_score": baseline.score,
                    "candidates": record.decision.candidate_count(),
                    "omissions": record.decision.omitted_count(),
                    // Why candidates were left out, bounded: the reason a
                    // decision sends nothing is otherwise unrecorded.
                    "omission_reasons": record.decision.omissions.iter().take(4)
                        .map(|(label, reason)| json!([label, reason.chars().take(200).collect::<String>()]))
                        .collect::<Vec<_>>(),
                    "horizon_seconds": record.decision.horizon_seconds,
                    "review_ns": record.review_ns,
                    "send_authorized": record.send_authorized,
                    "prepared_commands": record.plan.commands.len(),
                    "certificate": record.certificate,
                    "would_send": !record.send_authorized && chosen.is_some_and(|c| c.candidate.risk_increasing),
                    "decision_shadow": decision_shadow,
                });
                runlog.emit(
                    log(Reason::DecisionTaken)
                        .hash(&record.decision.basis_sha256)
                        .detail(&format!("{:?}", record.decision.choice))
                        .diagnostic(diagnostic),
                );
            }
            None => {
                runlog.emit(
                    log(Reason::DecisionRefused)
                        .detail(note.refusal.as_deref().unwrap_or("unknown"))
                        .diagnostic(json!({
                            "engine_sequence": note.sequence,
                            "now_ns": note.now_ns,
                            "trigger": note.trigger,
                            "elapsed_ns": note.elapsed_ns,
                            "refusal": note.refusal,
                        })),
                );
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    /// The independent Learner builds releases from committed real evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_lifecycle: Option<crate::model_lifecycle::Policy>,
    /// Public market learning by the independent learner process
    /// (`learner`): it reads this instance's committed Core WAL and
    /// keeps a market model candidate. It needs and grants no economic
    /// scope and installs no model independently of `model_lifecycle`,
    /// whose own learner covers the same evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_learning: Option<crate::model_lifecycle::public_learner::PublicLearning>,
    #[serde(default = "default_wal_bytes")]
    pub maximum_core_wal_bytes: u64,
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
    /// Group commit of public observation records in the Core WAL.
    #[serde(default)]
    pub wal_group_commit: GroupCommitConfig,
    /// Rotate the core WAL into segment files of about this size. With
    /// checkpoints, sealed segments covered by verified recovery and consumer
    /// watermarks are deleted and leave the byte budget; without rotation nothing can be
    /// reclaimed. None (default): one file.
    #[serde(default)]
    pub core_wal_segment_bytes: Option<u64>,
    /// Kernel state checkpoints of the core WAL (default on).
    #[serde(default)]
    pub core_wal_checkpoint: CheckpointConfig,
    /// Sample allocated bytes and filesystem headroom before admitting traffic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_budget: Option<crate::storage_budget::Config>,
    #[serde(default)]
    pub control_socket: Option<PathBuf>,
    /// Read-only status socket (`<instance>/status.sock`). Absent: no status
    /// endpoint is served; `exchange-connectors status --socket` cannot connect.
    #[serde(default)]
    pub status_socket: Option<PathBuf>,
    #[serde(default)]
    pub execution: Option<crate::driver::Config>,
    /// Explicit authenticated account reads for the no-send Shadow command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_observation: Option<crate::driver::AccountObservation>,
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
            engine.apply(Event::RequestObserved {
                time,
                used,
                request: None,
            })?;
        }
        Ok(())
    }
}
struct ObservedUsage {
    sent_ms: u64,
    received_ms: u64,
    counters: std::collections::BTreeMap<String, u64>,
}
/// Commit service completion before the next authorization in the writer FIFO.
fn persist_official_completion(
    public: &mut PublicRequests,
    engine: &mut Engine,
    record: &Record,
    wall_ms: u64,
    minimum_request_ns: u64,
) -> Result<()> {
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
    /// After startup work that is not a turn of the loop: the time it took
    /// is not a stall, a divergence of the two clocks during it still is.
    pub(crate) fn settle(&mut self, mono_ns: u64, wall_ns: u64) {
        let gap_ns = std::mem::replace(&mut self.gap_ns, u64::MAX);
        self.pending = self.sample(mono_ns, wall_ns);
        self.gap_ns = gap_ns;
    }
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
    /// Checkpoints kept. Core segments are reclaimed only once this many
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
/// Upper bound of one preallocated ingress queue slot.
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
            Err("execution that may quote requires model_lifecycle.mandate.maximum_market_age_ns".into())
        }
        Some(age) if age == 0 || age > MAXIMUM_EXECUTION_MARKET_AGE_NS => Err(format!(
            "model_lifecycle.mandate.maximum_market_age_ns ({age}) must be positive and at most \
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
    validate_scheduler_timing(config, execution, false)
}

fn validate_scheduler_timing(
    config: &ConfigFile,
    execution: &crate::driver::Config,
    account_observation: bool,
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
    if !account_observation && admission >= ttl {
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
    if !account_observation && needed >= ttl {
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
    let interval = (!account_observation).then(|| core.safety_policy.renewal_interval_ms());
    let pools = crate::binance_request_load::pools_from_limits(&core.requests.budget.limits)?;
    crate::binance_request_load::check_scheduler(&config.binding, recovery, interval, &pools)?;
    // (what, queries each, period): the cycles that start at most once per
    // period.
    let binding = &config.binding;
    let full = crate::auto_recovery::FULL_QUERIES_WITHOUT_COMMISSION;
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
    let deadman_costs = interval.map(|_| {
        core.requests.command_costs.get(Kind::Deadman.cost_key())
            .ok_or("missing deadman request costs")
    }).transpose()?;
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
        let renewals = interval.map_or(0, |interval| (limit.window_ms / interval.max(1)).saturating_add(1));
        let mut deadman_each = deadman_costs.and_then(|costs| costs.get(dimension)).copied().unwrap_or(0);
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
/// durable record whose fsync covers every earlier Core
/// record.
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
#[derive(Serialize)]
pub struct Report {
    pub environment: crate::Environment,
    pub deployment: String,
    /// Incomplete final Core records dropped on resume.
    pub repaired_tails: Vec<TornTail>,
    pub clean_shutdown: bool,
    pub decision_shadow_no_send: bool,
    pub account_observation: bool,
    pub decisions: u64,
    pub decisions_chosen: u64,
    pub decisions_unknown: u64,
    pub decision_refusals: u64,
    pub request_diagnostics: crate::session::RequestDiagnosticCounts,
    pub trading_sends: crate::rest::TradingSendCounts,
    pub economic_candidates: u64,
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
    /// Shared fence for public and authenticated decision Shadow.
    pub fn validate_shadow_fence(&self) -> Result<()> {
        if self.execution.is_some() || self.control_socket.is_some() {
            return Err("Decision Shadow requires no execution or control socket".into());
        }
        if self.private != self.account_observation.is_some() {
            return Err("Shadow private evidence requires an explicit account_observation policy".into());
        }
        if !self.private {
            for caps in [&self.core.contract.capabilities, &self.binding.contract.capabilities] {
                if caps.post_only || caps.cancel || caps.amend_loses_priority
                    || caps.reduce_only_limit || caps.reduce_only_market
                {
                    return Err("public Shadow requires disabled execution capabilities".into());
                }
            }
        }
        if self.runlog.is_none() {
            return Err("Decision Shadow requires a runlog".into());
        }
        Ok(())
    }
    fn observation_scheduler(&self) -> Option<crate::driver::Config> {
        self.account_observation.as_ref().map(|policy| {
            policy.scheduler(state_dir(self).join("account-shadow.authority.json"))
        })
    }

    pub fn validate_execution_start(&self) -> Result<()> {
        self.validate()?;
        self.validate_execution_scope()?;
        mm_core::engine::State::new(self.core.clone())?;
        Ok(())
    }

    fn validate_execution_scope(&self) -> Result<()> {
        if !self.private
            || self.execution.as_ref().is_none_or(|execution| execution.emergency_only)
            || self.account_observation.is_some()
            || self.public_requests.is_some()
            || self.control_socket.is_none()
            || self.runlog.is_none()
            || (self.core.mandate.operating.is_none() && self.core.mandate.identification.is_none())
        {
            return Err("execution requires a primary sender, private evidence, a control socket, a runlog and an operating or identification mandate".into());
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.binding.validate()?;
        if let Some(observation) = self.observation_scheduler() {
            self.validate_shadow_fence()?;
            if [&self.core_wal, &self.stop_file].iter().any(|path| {
                same_file(&observation.authority, path)
            }) {
                return Err("account Shadow lease path overlaps the instance's evidence or stop path".into());
            }
            observation.recovery.validate()?;
            if observation.clock_check_interval_ms == 0 || observation.server_uncertainty_ms == 0 {
                return Err("account Shadow requires positive clock-check interval and uncertainty".into());
            }
            validate_scheduler_timing(self, &observation, true)?;
        }
        if let Some(storage) = &self.storage_budget {
            storage.validate()?;
        }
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
        if self.execution.is_none() && self.account_observation.is_none() {
            if self.binding.contract.fee_schedule.is_some() || self.core.contract.fee_schedule.is_some() {
                return Err("public observation cannot establish account commission; fee_schedule must be null".into());
            }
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
        if self.core_wal_segment_bytes.is_some_and(|bytes| bytes <= 84)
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
        if let Some(public) = &self.public_learning {
            public.validate()?;
            let public_directory = resolved_state_path(&public.directory)?;
            if public_directory == resolved_state_path(&state_dir(self))? {
                return Err("public learner directory must not be the instance directory itself".into());
            }
            if let Some(lifecycle) = &self.model_lifecycle {
                let model_directory = lifecycle.directory.clone()
                    .unwrap_or_else(|| state_dir(self).join("model"));
                if public_directory == resolved_state_path(&lifecycle.learner_directory)?
                    || public_directory == resolved_state_path(&model_directory)?
                {
                    return Err("public learner directory must be separate from lifecycle state".into());
                }
            }
        }
        if let Some(policy) = &self.model_lifecycle {
            policy.validate()?;
            self.public_learning
                .as_ref()
                .ok_or("model lifecycle requires the public Learner publication")?;
            if self.core.mandate.expires_ns.is_none() {
                return Err("model lifecycle requires a finite Core authorization end".into());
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
            if !execution.emergency_only && self.model_lifecycle.is_none() {
                return Err("execution that may quote requires the economic Learner model lifecycle".into());
            }
            validate_execution_freshness(
                execution,
                self.public_learning.as_ref().map(|public| public.maximum_market_age_ns),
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
            || self.stop_file == self.core_wal
        {
            return Err("invalid service identity/resources/paths".into());
        }
        if let Some(alerts) = &self.alerts {
            alerts.validate()?;
            for path in [&alerts.file, &alerts.previous_file()] {
                if beside_wal(path, &self.core_wal)
                    || [&self.core_wal, &self.stop_file]
                        .iter().any(|other| same_file(path, other))
                {
                    return Err("active and rotated alerts must be separate from WAL and stop files".into());
                }
            }
        }
        if let Some(runlog) = &self.runlog {
            runlog.validate()?;
            if [&self.core_wal, &self.stop_file]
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
/// (segments, checkpoints, temporaries).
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
            .is_some_and(|p| p == directory)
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
/// A finite duration stops the service after the interval. None runs until stop_file appears.
pub fn run(config: ConfigFile, resume: bool, duration: Option<Duration>) -> Result<Report> {
    config.validate_execution_scope()?;
    // Sibling deployments share the account/IP request scopes and may see the same
    // available collateral. Keep the lock for the entire ordinary sender lifetime.
    let instance = state_dir(&config).canonicalize().map_err(|error| error.to_string())?;
    let root = instance.parent().ok_or("Live instance has no state root")?;
    let sender_slot = std::fs::File::open(root).map_err(|error| error.to_string())?;
    sender_slot.try_lock().map_err(|error| format!("cannot acquire the single Live sender slot: {error}"))?;
    run_claimed(config, resume, duration, None, false)
}
/// Run the no-send decision diagnostic with the configured evidence sources.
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
        None,
        &wall_ns,
        Some(crate::signals::requested()),
        VenueIo::production(),
        decision_shadow,
    )
}
/// How the execution driver reaches the venue: its REST client, account
/// credentials and clock probe (`driver::Link`). The production
/// `VenueIo::production` is the only constructor, and only the production
/// entry (`run_claimed`) supplies the production dependencies
/// production client (`Client::new`: public DNS, webpki roots, no proxy),
/// `Credentials::from_env` and the system wall clock. Stream workers reach
/// the configured venue through its stream adapter.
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
    fn link(
        &self,
        binding: &Binding,
        timeout: Duration,
        maximum_bytes: usize,
    ) -> Result<crate::driver::Link> {
        (self.link)(binding, timeout, maximum_bytes)
    }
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
/// Whether emergency exit has a command to plan/send or an approved held
/// disposal flow to select at `now_ns`.
pub fn exit_work_pending(state: &mm_core::engine::State, now_ns: u64) -> Result<bool> {
    if state
        .commands
        .keys()
        .any(|id| state.safety_sendable(*id, now_ns))
    {
        return Ok(true);
    }
    let next = state.next_command_id()?;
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
/// `run_with_clock`, with a stop request besides the stop file and the
/// duration: the production entry passes the flag its SIGTERM/SIGINT
/// handler sets (`signals`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_stoppable(
    config: ConfigFile,
    resume: bool,
    duration: Option<Duration>,
    claimed: Option<u64>,
    mut injected_exit: Option<Box<dyn StopExit>>,
    wall: &dyn Fn() -> u64,
    stop_requested: Option<&AtomicBool>,
    io: VenueIo,
    decision_shadow: bool,
) -> Result<Report> {
    use crate::runlog::{Category, Event as Log, Reason, Stage};
    config.validate()?;
    let observation_scheduler = config.observation_scheduler();
    let account_observation = observation_scheduler.is_some();
    if account_observation && !decision_shadow {
        return Err("account_observation is available only through the no-send Shadow command".into());
    }
    if account_observation && (injected_exit.is_some() || claimed.is_some()) {
        return Err("account Shadow cannot use an execution exit or trading authority".into());
    }
    let scheduler = config.execution.as_ref().or(observation_scheduler.as_ref());
    let watchdog_configuration_hash = crate::watchdog::configuration_hash(&config)?;
    if decision_shadow {
        config.validate_shadow_fence()?;
    }
    // A resumed WAL's deployment binding is part of its persisted identity.
    // Inspect it read-only before recovery can repair a torn tail, quarantine
    // checkpoint files, append Restart, create Core WALs, or arm egress.
    if resume {
        let state = Engine::inspect_state(
            &config.core_wal,
            config.maximum_record_bytes,
            config.wal_tail_policy,
        )?;
        config.binding.check_state(&state)?;
    }
    if config.stop_file.exists() {
        return Err("remove existing stop file before starting service".into());
    }
    let storage_monitor = config
        .storage_budget
        .as_ref()
        .map(|budget| {
            let mut paths = vec![config.core_wal.as_path()];
            if let Some(alerts) = &config.alerts {
                paths.push(&alerts.file);
            }
            let diagnostic_dirs = config.runlog.iter().map(|runlog| runlog.directory.as_path());
            crate::storage_budget::Monitor::start(budget, &paths, diagnostic_dirs)
        })
        .transpose()?;
    // Before WALs are created and before any worker can resolve or connect.
    crate::network::arm(&state_dir(&config))?;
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
        let marker = state_dir(&config).join("handback.json");
        let claimed = match std::fs::read(&marker) {
            Ok(bytes) => {
                let value: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|_| "handback.json is not JSON")?;
                if value["schema"] != "mm-handback-v1" { return Err("unknown handback schema".into()); }
                Some(value["last_sequence"].as_u64().ok_or("handback sequence missing")?)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("{}: {error}", marker.display())),
        };
        let resumed = Engine::resume_with_handback(
            &config.core_wal,
            config.maximum_record_bytes,
            config.wal_tail_policy,
            claimed,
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
    let learner_reads_wal = config.public_learning.is_some();
    if learner_reads_wal {
        engine.allow_journal_reader_group()?;
    }
    engine.set_journal_segment_bytes(config.core_wal_segment_bytes)?;
    engine.set_checkpoint_policy(config.core_wal_checkpoint.policy())?;
    engine.set_journal_maximum_bytes(config.maximum_core_wal_bytes)?;
    let (soft, reserved) = config.core_wal_reserves();
    engine.set_journal_reserves(soft, reserved)?;
    config.binding.bind_engine(&mut engine)?;
    let group = config.wal_group_commit.bounds();
    engine.set_group_commit(group)?;
    let last_stop = engine.state().previous_service_stop.clone();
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
    session.configure_shadow(decision_shadow, account_observation);
    session.defer_economic_review();
    let mut lifecycle = if let Some(policy) = &config.model_lifecycle {
        let mut lifecycle = crate::model_lifecycle::Lifecycle::start(
            policy.clone(),
            &config.binding,
            &state_dir(&config),
            decision_shadow,
        )?;
        lifecycle.restore(&engine, &mut session)?;
        Some(lifecycle)
    } else {
        None
    };
    let origin = Instant::now();
    // The economic deadline is absolute Unix time. Restart must count the
    // wall interval spent stopped, while a regressed wall cannot rewind WAL.
    let startup_wall_ns = wall();
    let base_ns = absolute_clock_base(engine.state().clock_ns, startup_wall_ns)?;
    // Shadow can collect evidence before a release is available.
    let model_status = match (engine.state().model.as_ref(), &lifecycle) {
        (Some(model), _) => format!(
            "ModelConfigured {}; decisions require a control snapshot and current facts",
            model.sha256()?
        ),
        (None, Some(_)) => {
            "ModelWarming: the model lifecycle installs the Learner's publication".to_string()
        }
        (None, None) => "ModelUnavailable: no model lifecycle configured".to_string(),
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
            ("account_observation", i128::from(account_observation)),
        ],
    );
    if runlog_guard.is_none() && config.runlog.is_some() {
        alerts.emit(
            crate::alerts::Kind::IncidentDiagnostics,
            "configured runlog could not start; see service stderr",
            Some(engine.wal_sequence()),
        );
    }
    let mut incident_failure_reported = false;
    let mut report_incident_failure = |sequence| {
        if !incident_failure_reported && runlog.persistence_errors() > 0 {
            incident_failure_reported = true;
            let reason = "runlog diagnostics are incomplete";
            eprintln!("{reason}");
            alerts.emit(crate::alerts::Kind::IncidentDiagnostics, reason, Some(sequence));
        }
    };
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
    alert_watch.observe(&alerts, &engine);
    // Read-only status for operators (final design §15.7): a Core snapshot
    // written atomically at most once a second; readers never touch the
    // process or its control socket.
    let status_path = state_dir(&config).join("status.json");
    let mut status_written: Option<Instant> = None;
    let mut published_core_cut = if learner_reads_wal {
        engine.commit_pending()?;
        Some(crate::model_lifecycle::CoreWatermark::publish(&state_dir(&config), &engine)?)
    } else {
        None
    };
    // The checkpoint being encoded and written off the single writer: its
    // result, when it began, and the writer's own time spent beginning it.
    let mut checkpoint_job: Option<(
        std::sync::mpsc::Receiver<Result<mm_core::engine::CheckpointFile>>,
        Instant,
        std::time::Duration,
        Option<std::fs::File>,
    )> = None;
    if decision_shadow && lifecycle.is_some() && engine.state().model.is_none() {
        runlog.emit(
            Log::new(Category::Model, Reason::ModelLifecycle)
                .detail("model lifecycle started without an installed model: waiting for the Learner's publication"),
        );
        eprintln!("shadow: {model_status}");
    }
    if decision_shadow && lifecycle.is_none() {
        runlog.emit(
            Log::new(Category::Model, Reason::GateBlockedModelUnavailable)
                .detail("ModelUnavailable: shadow has no model lifecycle; read-only collection, no decisions"),
        );
        eprintln!("shadow: {model_status}; read-only collection");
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
            .wal_seq(engine.wal_sequence())
            .value("replayed", origin.replayed)
            .value("rejected", origin.rejected.len() as u64);
        if let Some(checkpoint) = origin.checkpoint {
            event = event.value("checkpoint", checkpoint);
        }
        runlog.emit(event);
    }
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
    if let Some(execution) = scheduler {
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
    let mut driver = scheduler.cloned()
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
                account_observation,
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
    let mut public_requests = if scheduler.is_none() && io.public_authorities {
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
        scheduler.is_none() && public_requests.is_none(),
    ));
    let (budget_tx, budget_rx) = mpsc::sync_channel(config.maximum_batch_records);
    let broker = if scheduler.is_some() || public_requests.is_some() {
        Some(crate::broker::Broker::new(
            budget_tx,
            Duration::from_millis(config.timeout_ms),
            &engine.state().requests,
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
        let options = stream::Options {
            reference_market: config.binding.contract.identity.reference_market.as_ref().map(|r| r.symbol.clone()),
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
            let result = options.venue.execution_adapter().run_stream(options, &mut |mut r| {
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
            });
            if let Err(reason) = result {
                let _ = tx.send(Err((private, reason)));
            }
        }));
    }
    drop(tx);
    let mut records = 0u64;
    let mut maximum_ingress_lag_ns = 0u64;
    let mut last_ingress_lag_ns = None;
    let mut core_cut_published = Instant::now();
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
    // Journal replay and learning recovery ran since that sample. They are
    // not a stalled loop: only the two clocks diverging during them counts.
    clock.settle(
        u64::try_from(origin.elapsed().as_nanos()).map_err(|_| "service clock overflow")?,
        wall(),
    );
    let mut clock_jumps = 0u64;
    let mut authority_minimum_request_ns = base_ns;
    // Latest connections a record came from.
    let mut public_connection: Option<u32> = None;
    let mut private_connection: Option<u32> = None;
    let mut overloads = OverloadWindow::new(
        config.public_overload.maximum,
        Duration::from_millis(config.public_overload.window_ms),
    );
    let backlog_ns = scheduler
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
        if decision_shadow {
            return;
        }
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
        runlog.emit(event.wal_seq(engine.wal_sequence()));
        if !matches!(outcome, StopExitOutcome::Settled { .. }) {
            alerts.emit(
                crate::alerts::Kind::StopExit,
                &format!("{outcome:?}; venue deadman remains"),
                Some(engine.wal_sequence()),
            );
            eprintln!("emergency exit before stop incomplete: {outcome:?}; venue deadman remains");
        }
    };
    let mut last_status: Option<Instant> = None;
    let result = (|| -> Result<()> {
        loop {
            if let Some(driver) = &mut driver { driver.begin_mutation_turn(); }
            report_incident_failure(engine.state().sequence);
            // Sticky: no cancel/flatten is attempted because every request
            // would be refused locally. Resting orders fall to the venue
            // dead-man timer; the notice records the residual exposure.
            if let Some(notice) = crate::network::halt_notice() {
                engine.apply(Event::Trip {
                    reason: "compliance_halt".into(),
                })?;
                report_input_fault(&runlog, &alerts, engine.state(), config.private, notice);
                failures += 1;
                return Err(
                    "compliance halt; service stopped and restart is refused until the halt file is cleared"
                        .into(),
                );
            }
            let storage_fault = if shutdown_deadline.is_none() {
                storage_monitor.as_ref().and_then(|monitor| monitor.fault())
            } else {
                None
            };
            if let Some(reason) = &storage_fault {
                eprintln!("storage budget controlled stop: {reason}");
                alerts.emit(crate::alerts::Kind::WalBudget, reason, Some(engine.wal_sequence()));
                runlog.emit(Log::new(Category::Wal, Reason::HaltWalBudget).detail(reason));
            }
            if shutdown_deadline.is_none()
                && (storage_fault.is_some()
                    || startup_interrupted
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
                eprintln!("shutdown requested at core sequence {}, grace_ms={}",
                    engine.state().sequence, wait.as_millis());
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
                engine.commit_pending()?;
                let detail = format!(
                    "monotonic clock advanced {} ms while the wall clock advanced {} ms",
                    jump.mono_gap_ns / 1_000_000,
                    jump.wall_gap_ns / 1_000_000
                );
                runlog.emit(
                    Log::new(Category::Process, Reason::ClockJump)
                        .wal_seq(engine.wal_sequence())
                        .value("mono_gap_ms", jump.mono_gap_ns / 1_000_000)
                        .value("wall_gap_ms", jump.wall_gap_ns / 1_000_000)
                        .detail(&detail),
                );
                alerts.emit(
                    crate::alerts::Kind::ClockJump,
                    &detail,
                    Some(engine.wal_sequence()),
                );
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
                engine.commit_pending()?;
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
                                report_input_fault(&runlog, &alerts, engine.state(), false, reason);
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
            if let Some(control) = &control {
                control.poll(&mut engine, now, || {
                    if let Some(driver) = &mut driver {
                        driver.invalidate_pending();
                    }
                })?;
            }
            // Publish the latest core status snapshot for the read-only status
            // socket. This only reads committed state and writes to the shared
            // publish unit; it never touches Engine, so it cannot block the hot
            // path. The control socket read timeout was shortened to 10 ms so
            // a local status viewer cannot hold up market processing.
            // At most every STATUS_INTERVAL: the snapshot is a diagnostic
            // copy of committed state, and rebuilding it on every turn was a
            // large share of the loop's CPU.
            if last_status.is_none_or(|at: Instant| at.elapsed() >= STATUS_INTERVAL) {
                let runtime = crate::status_server::RuntimeStatus {
                    ingress_records: records,
                    retained_wal_bytes: engine.retained_wal_bytes(),
                    shed_records: dropped,
                    runlog_dropped_records: runlog.dropped(),
                    runlog_truncated_diagnostics: runlog.truncated_diagnostics(),
                    runlog_persistence_errors: runlog.persistence_errors(),
                    last_ingress_lag_ns,
                    maximum_ingress_lag_ns,
                    public_requests_ready: public_requests
                        .as_ref()
                        .map(|_| gate.load(Ordering::Relaxed)),
                    public_requests_not_before_ms: public_requests
                        .as_ref()
                        .filter(|public| !public.bootstrap_pending)
                        .map(|public| {
                            public.proof.not_before_ms.max(
                                engine.state().requests.budget.blocked_until_ms,
                            )
                        }),
                    decisions: session.decision_counts().0,
                    decisions_chosen: session.decision_counts().1,
                    decisions_unknown: session.decision_counts().2,
                    decision_refusals: session.decision_counts().3,
                    request_diagnostics: session.request_diagnostic_counts(),
                    economic_candidates: session.economic_candidates(),
                    trading_sends: driver.as_ref().map_or_else(
                        crate::rest::TradingSendCounts::default,
                        crate::driver::Driver::trading_send_counts,
                    ),
                };
                crate::status_server::publish(&status_shared, now, runtime, || {
                    mm_core::status::snapshot(&engine.state(), now)
                });
                last_status = Some(Instant::now());
            }
            // Drain a bounded batch of ingress records per turn. The batch is
            // bounded by maximum_batch_records so a continuously full queue cannot starve
            // the safety/lease driver tick: the driver runs every loop iteration,
            // not only when the ingress queue is empty.
            let mut drained = 0usize;
            // A due checkpoint ends the batch early, so checkpoints follow
            // the record count however the ingress is batched.
            let mut checkpoint_cut = false;
            let mut checkpoint_slot = None;
            let mut checkpoint_contended = false;
            // A batch is also bounded in time: the turn's clock sample, the
            // driver tick and the deadlines must not wait for a full batch of
            // slow records, and a long drain would read as a stalled process.
            let draining = Instant::now();
            let mut drain_cut = false;
            while drained < config.maximum_batch_records {
                // Not while one is still being written: the next begins when
                // that one has finished, and ingress is not held for it.
                if checkpoint_job.is_none() && engine.checkpoint_due() {
                    if engine.checkpoint_requires_priority() {
                        checkpoint_cut = true;
                        break;
                    }
                    if !checkpoint_contended {
                        match crate::model_lifecycle::try_background_work(&config.core_wal) {
                            Ok(Some(slot)) => {
                                checkpoint_slot = Some(slot);
                                checkpoint_cut = true;
                                break;
                            }
                            Ok(None) => checkpoint_contended = true,
                            Err(reason) => {
                                runlog.emit(Log::new(Category::Wal, Reason::CoreCheckpointFailed)
                                    .wal_seq(engine.wal_sequence()).detail(&reason));
                                checkpoint_cut = true;
                                break;
                            }
                        }
                    }
                }
                if drained > 0 && draining.elapsed() >= MAXIMUM_DRAIN {
                    drain_cut = true;
                    break;
                }
                // Overloads first: they decide what the next record is worth.
                if overload_private.latest().is_some() {
                    engine.commit_pending()?;
                    runlog.emit(
                        Log::new(Category::Connection, Reason::PrivateIngressOverload).stream(true),
                    );
                    session.disconnect(&mut engine, true)?;
                    report_input_fault(&runlog, &alerts, engine.state(), true, "private ingress overload: evidence lost".into());
                    failures += 1;
                    engine.commit_pending()?;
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
                    report_input_fault(&runlog, &alerts, engine.state(), false, format!(
                                "public ingress overload: backlog of connection {connection} dropped"
                            ));
                    failures += 1;
                    if overloads.exceeded(Instant::now()) {
                        engine.apply(Event::Trip {
                            reason: PUBLIC_OVERLOAD_HALT.into(),
                        })?;
                        engine.commit_pending()?;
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
                        engine.commit_pending()?;
                        session.disconnect_public(&mut engine, PUBLIC_WAL_RESERVE)?;
                        report_input_fault(&runlog, &alerts, engine.state(), false, format!(
                                    "{PUBLIC_WAL_RESERVE}: public observation stopped for this run"
                                ));
                        runlog.emit(
                            Log::new(Category::Connection, Reason::PublicStoppedWalReserve)
                                .stream(false)
                                .epoch(record.connection.into())
                                .wal_seq(engine.wal_sequence()),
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
                        connections.record(&runlog, &record);
                        records = records.checked_add(1).ok_or("record count overflow")?;
                        let now = base_ns
                            .checked_add(
                                u64::try_from(origin.elapsed().as_nanos())
                                    .map_err(|_| "service clock overflow")?,
                            )
                            .ok_or("service clock overflow")?;
                        let ingress_lag = now.saturating_sub(record.receive_ns);
                        maximum_ingress_lag_ns = maximum_ingress_lag_ns.max(ingress_lag);
                        last_ingress_lag_ns = Some(ingress_lag);
                        latency.record(Stage::IngressLag, ingress_lag);
                        if !decision_shadow {
                            crate::stage_marks::begin_if_idle(ingress_lag);
                        }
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
                        if let Some(execution) = scheduler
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
                            report_input_fault(&runlog, &alerts, engine.state(), true, "input delivery deadline exceeded".into());
                            runlog.emit(
                                Log::new(Category::Connection, Reason::ReconnectDeliveryDeadline)
                                    .stream(true)
                                    .epoch(record.connection.into())
                                    .value("lag_ns", now.saturating_sub(record.receive_ns)),
                            );
                            failures += 1;
                            continue;
                        }
                        if matches!(record.kind.as_str(), "disconnect" | "private_disconnect") {
                            // The worker's reason is not otherwise retained.
                            eprintln!(
                                "{} connection {} ended: {}",
                                record.kind,
                                record.connection,
                                record.payload["reason"].as_str().unwrap_or("unspecified")
                            );
                            if let Some(driver) = &mut driver {
                                driver.reset_recovery(&mut engine)?;
                            }
                        }
                        let raw = record.raw.as_deref().map(str::as_bytes);
                        if decision_shadow {
                            crate::stage_marks::begin(ingress_lag);
                        }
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
                                        .public_sampled_provenance_at(
                                            &mut engine,
                                            raw,
                                            record.receive_ns,
                                            now,
                                            Some(record.connection),
                                            record.wall_time_ns,
                                            record.sampled_receive_ns,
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
                        if decision_shadow {
                            for (mark, ns) in crate::stage_marks::finish() {
                                latency.record(Stage::of_mark(mark), ns);
                            }
                        }
                        emit_decision_notes(&runlog, &mut session, decision_shadow);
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
                        // No commit here (PR 87): the Core journal commits on its
                        // own when a group bound is reached at an append
                        // (`Journal::append_deferred`), the batch is committed
                        // at its end, and every send's durable attempt commits
                        // all before it, the canonical fact prefix included.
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
                            report_input_fault(&runlog, &alerts, engine.state(), record.kind.starts_with("private"), reason);
                        }
                    }
                    Err((private, reason)) => {
                        engine.commit_pending()?;
                        runlog.emit(
                            Log::new(Category::Connection, Reason::StreamWorkerExhausted)
                                .stream(private)
                                .detail(&reason),
                        );
                        session.disconnect(&mut engine, private)?;
                        report_input_fault(&runlog, &alerts, engine.state(), private, reason);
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
                let (decisions, chosen, unknown, refusals) = session.decision_counts();
                let now_counts = crate::runlog::Rates {
                    events: drained as u64,
                    decisions,
                    chosen,
                    unknown,
                    refusals,
                    sends: engine.taken_commands(),
                    fills: engine.state().ledger.trade_count() as u64,
                };
                latency.record_rates(crate::runlog::Rates {
                    events: now_counts.events,
                    decisions: now_counts.decisions.saturating_sub(last_counts.decisions),
                    chosen: now_counts.chosen.saturating_sub(last_counts.chosen),
                    unknown: now_counts.unknown.saturating_sub(last_counts.unknown),
                    refusals: now_counts.refusals.saturating_sub(last_counts.refusals),
                    sends: now_counts.sends.saturating_sub(last_counts.sends),
                    fills: now_counts.fills.saturating_sub(last_counts.fills),
                });
                last_counts = now_counts;
            }
            let committing = Instant::now();
            let admission_flushing = engine.journal_flush_in_progress()?;
            if !admission_flushing {
                engine.commit_pending()?;
            }
            latency.record_since(Stage::WalCommit, committing);
            // An order write not yet at its socket is checked once against
            // what this batch committed; a record alone never revokes it.
            if !admission_flushing && checkpoint_cut {
                let started = Instant::now();
                // Retiring a WAL segment must not erase unexported evidence.
                // The writer makes the journal durable and takes the state;
                // encoding, the read-back check and the synced write run on
                // their own thread.
                let begun = engine.checkpoint_begin();
                let spawned = begun.and_then(|work| {
                    let (sender, receiver) = std::sync::mpsc::channel();
                    std::thread::Builder::new()
                        .name("core-checkpoint".into())
                        .spawn(move || {
                            // Linux nice is per-thread; other Unix targets may
                            // lower the whole Trader process with setpriority.
                            #[cfg(target_os = "linux")]
                            crate::model_lifecycle::lower_priority();
                            let _ = sender.send(work.write());
                        })
                        .map(|_| receiver)
                        .map_err(|e| format!("checkpoint thread: {e}"))
                });
                match spawned {
                    Ok(receiver) => checkpoint_job = Some((receiver, started, started.elapsed(), checkpoint_slot)),
                    // A missing checkpoint only leaves the WAL to grow toward
                    // its budget; a failed commit has poisoned the journal
                    // and the next durable record stops the service.
                    Err(reason) => {
                        let _ = engine.checkpoint_failed();
                        runlog.emit(
                            Log::new(Category::Wal, Reason::CoreCheckpointFailed)
                                .wal_seq(engine.wal_sequence())
                                .detail(&reason),
                        )
                    }
                }
            }
            let written = if admission_flushing {
                None
            } else {
                checkpoint_job.as_ref().and_then(|(receiver, _, _, _)| {
                    match receiver.try_recv() {
                        Ok(result) => Some(result),
                        Err(std::sync::mpsc::TryRecvError::Empty) => None,
                        Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            Some(Err("checkpoint thread ended without a result".into()))
                        }
                    }
                })
            };
            // The job is taken only once its result has arrived: taking it
            // while the thread still writes would drop the receiver, and
            // the written checkpoint would never be completed (nothing
            // pruned, nothing reclaimed).
            if let Some(result) = written
                && let Some((_, started, begin, _slot)) = checkpoint_job.take()
            {
                let finishing = Instant::now();
                let mut watermarks = None;
                let finished = match result {
                    Ok(file) => {
                        let retention = crate::model_lifecycle::learner::try_lock_retention(&config);
                        let limits = match &retention {
                            Ok(_) => crate::model_lifecycle::learner::retention_watermarks(
                                &config,
                                engine.committed_watermark().0,
                            ),
                            Err(reason) => Err(reason.clone()),
                        };
                        let limit = match limits {
                            Ok(cuts) => {
                                let limit = cuts.limit();
                                watermarks = Some(cuts);
                                limit
                            }
                            Err(reason) => {
                                runlog.emit(Log::new(Category::Wal, Reason::CoreCheckpointFailed)
                                    .wal_seq(engine.wal_sequence())
                                    .detail(&format!("keeping Core WAL for learner: {reason}")));
                                0
                            }
                        };
                        let result = engine.checkpoint_finish_through(file, limit);
                        drop(retention);
                        result
                    }
                    Err(reason) => {
                        let _ = engine.checkpoint_failed();
                        Err(reason)
                    }
                };
                match finished {
                    Ok(report) => {
                        let mut checkpoint = Log::new(Category::Wal, Reason::CoreCheckpoint)
                            .wal_seq(engine.wal_sequence())
                            .value("record", report.sequence)
                            .value("bytes", report.bytes)
                            .value("reclaimed", report.reclaimed.len() as u64)
                            .value("removed", report.removed.len() as u64)
                            .value("first_retained_sequence", report.first_retained_sequence)
                            .value("retained_sealed_segments", report.retained_sealed_segments as u64)
                            .value("wal_budget_used_bytes", report.wal_budget_used_bytes)
                            .value(
                                "elapsed_us",
                                u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX),
                            )
                            .value(
                                "writer_us",
                                u64::try_from((begin + finishing.elapsed()).as_micros())
                                    .unwrap_or(u64::MAX),
                            );
                        if let Some(lifecycle) = &lifecycle {
                            match lifecycle.reclaim_copies(engine.state()) {
                                Ok(removed) => checkpoint = checkpoint.value("model_control_copies_removed", removed),
                                Err(reason) => runlog.emit(
                                    Log::new(Category::Wal, Reason::CoreCheckpointFailed)
                                        .detail(&format!("model/control copy retention: {reason}")),
                                ),
                            }
                        }
                        if let Some(limit) = report.reclaim_through {
                            checkpoint = checkpoint.value("reclaim_through", limit);
                        }
                        if let Some(cuts) = watermarks {
                            for (name, cut) in [
                                ("public_learner_through", cuts.public_learner),
                                ("control_learner_through", cuts.control_learner),
                            ] {
                                if let Some(cut) = cut {
                                    checkpoint = checkpoint.value(name, cut);
                                }
                            }
                        }
                        runlog.emit(checkpoint);
                        log_removed_temporaries(&runlog, &report.removed_temporaries);
                    }
                    Err(reason) => runlog.emit(
                        Log::new(Category::Wal, Reason::CoreCheckpointFailed)
                            .wal_seq(engine.wal_sequence())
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
                engine.commit_pending()?;
                runlog.emit(
                    Log::new(Category::Gate, Reason::FeeScheduleExpired)
                        .wal_seq(engine.wal_sequence())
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
                    Some(engine.wal_sequence()),
                );
            }
            let no_backlog =
                drained < config.maximum_batch_records && !checkpoint_cut && !drain_cut;
            let emit_lifecycle_notes = |notes: Vec<crate::model_lifecycle::Note>, engine: &Engine| {
                        for note in notes {
                            let mut event = Log::new(Category::Model, Reason::ModelLifecycle)
                                .wal_seq(engine.wal_sequence())
                                .value("epoch", engine.state().model_epoch)
                                .detail(&format!("{:?}: {}", note.phase, note.detail));
                            if let Some(hash) = &note.model_sha256 {
                                event = event.hash(hash);
                            }
                            runlog.emit(event);
                        }
            };
            let serving = shutdown_deadline.is_none()
                && !config.execution.as_ref().is_some_and(|e| e.emergency_only);
            // The quiet point of this turn, if it is one: the queue is drained
            // and no stamped frame precedes the ceiling.
            let mut quiet = None;
            if no_backlog && serving {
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
                    quiet = Some(ceiling);
                }
            }
            // Let the Learner's result use the committed cut before this
            // turn's timer can add derived health or no-message evidence.
            // Protection and account gating remain on the writer.
            if !admission_flushing && serving && let Some(lifecycle) = &mut lifecycle {
                let at = quiet.unwrap_or(engine.state().clock_ns);
                let notes = lifecycle.tick(&mut engine, &mut session, at)?;
                emit_lifecycle_notes(notes, &engine);
                lifecycle.publish_status();
            }
            if !admission_flushing && let Some(ceiling) = quiet {
                let reviewed = session.tick_model(&mut engine, ceiling);
                emit_decision_notes(&runlog, &mut session, decision_shadow);
                reviewed?;
            }
            // Without a lifecycle nothing else gives a public source whose
            // stream resumed after a hole its new history origin, and every
            // later batch would carry that gap: a public learner would never
            // accept a record again. With no model installed there is no
            // posterior the hole could invalidate (the lifecycle applies the
            // same event under the same condition).
            if serving
                && lifecycle.is_none()
                && engine.state().model.is_none()
                && engine
                    .state()
                    .public_sources
                    .values()
                    .any(mm_core::input::PublicCursor::can_rebase_origin)
            {
                let now_ns = quiet.unwrap_or(0).max(engine.state().clock_ns);
                engine.apply(Event::PublicHistoryOrigin { now_ns })?;
            }
            if let Some(ceiling) = quiet
                && let Some(driver) = &mut driver
            {
                driver.prepare_timed_disposal(&mut engine, ceiling)?;
            }
            if !admission_flushing && let Some(ceiling) = quiet
                && engine.state().config.mandate.disposal_cutoff_ns.is_some_and(|cutoff| {
                    engine.state().clock_ns <= cutoff && cutoff < ceiling
                })
            {
                engine.apply(Event::TerminalCutoffPassed { now_ns: ceiling })?;
            }
            // Safety, leases, deadman, recovery and timeouts are served every
            // loop iteration under bounded ingress; they do not wait for a quiet
            // market or an empty ingress queue.
            let ticking = Instant::now();
            let tick = driver
                .as_mut()
                .map(|d| d.tick_with_ingress(&mut engine, &mut session, no_backlog))
                .and_then(|tick| match tick {
                    // Refused by the request budget before anything was
                    // recorded or sent: the next turn tries again. Stopping
                    // here took the Live service down on a busy second.
                    Err(reason) if crate::driver::budget_refused(&reason) => {
                        eprintln!("driver step deferred: {reason}");
                        None
                    }
                    other => Some(other),
                });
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
                        .wal_seq(engine.wal_sequence())
                        .detail(&reason),
                );
                engine.apply(Event::Trip {
                    reason: "driver_failure".into(),
                })?;
                report_input_fault(&runlog, &alerts, engine.state(), true, reason.clone());
                failures += 1;
                return Err(format!("scheduler driver failed: {reason}; service stopped").into());
            }
            if let Some(driver) = &mut driver {
                driver.release_cancel(&mut engine, &session)?;
            }
            if driver.as_ref().is_some_and(|d| d.bootstrapped()) {
                gate.store(true, Ordering::Relaxed);
            }
            watch.observe(&runlog, engine.state(), now);
            alert_watch.observe(&alerts, &engine);
            let admission_flushing = engine.journal_flush_in_progress()?;
            if !admission_flushing {
                latency.record_fsyncs(engine.journal_fsyncs());
            }
            latency.flush_if_due(&runlog);
            if !admission_flushing && status_written.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                status_written = Some(Instant::now());
                let _ = write_status(&status_path, engine.state());
            }
            if learner_reads_wal && !admission_flushing
                && core_cut_published.elapsed() >= Duration::from_secs(1)
            {
                core_cut_published = Instant::now();
                let (sequence, _) = engine.committed_watermark();
                if published_core_cut.as_ref().is_none_or(|cut| sequence > cut.sequence) {
                    match crate::model_lifecycle::CoreWatermark::publish(&state_dir(&config), &engine) {
                        Ok(cut) => published_core_cut = Some(cut),
                        Err(reason) => runlog.emit(
                            Log::new(Category::Wal, Reason::CoreCheckpointFailed)
                                .wal_seq(engine.wal_sequence())
                                .detail(&format!("committed Core watermark: {reason}")),
                        ),
                    }
                }
            }
            if let Some(driver) = &mut driver {
                if driver.unsent_dispatch() {
                    driver.revalidate_pending(&mut engine, &session)?;
                    if driver.dispatch_needs_commit() {
                        engine.commit_pending()?;
                    }
                }
                driver.finish_mutation_turn();
                if driver.unsent_dispatch() { std::thread::yield_now(); }
            }
            if drained == 0 && buffered.is_none() {
                // A bounded park avoids an idle spin while preserving
                // deadline turns; evidence wakes it at once. At 100 us the
                // idle loop ran ~10^4 turns/s, each rebuilding the status
                // snapshot and statting the stop file: 0.31 vCPU with no
                // model on the Tokyo host (perf, 2026-11-26), more than its
                // sustained CPU baseline. Every deadline the loop serves
                // (reviews >= 0.25 s, health and lease TTLs in seconds) is
                // far coarser than IDLE_PARK.
                match rx.recv_timeout(IDLE_PARK) {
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
        driver.finish_mutation_turn();
    }
    note_overload(&runlog, &mut overload_pending, overload_dropped);
    stop.store(true, Ordering::Relaxed);
    status_stop.store(true, Ordering::Relaxed);
    drop(budget_rx);
    drop(rx);
    let shutdown_teardown_started = Instant::now();
    let report = (|| -> Result<Report> {
        eprintln!("shutdown: joining {} stream workers", workers.len());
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
        alert_watch.observe(&alerts, &engine);
        // Final order state transitions and stop-exit records are evidence too.
        eprintln!("shutdown: committing final evidence, elapsed_ms={}",
            shutdown_teardown_started.elapsed().as_millis());
        let committed = engine.commit_pending();
        result?;
        committed?;
        engine.apply(Event::ServiceStopped { clean: clean_shutdown })?;
        if learner_reads_wal {
            crate::model_lifecycle::CoreWatermark::publish(&state_dir(&config), &engine)?;
        }
        Ok(Report {
            environment: config.binding.environment,
            deployment: config.binding.deployment.clone(),
            repaired_tails,
            clean_shutdown,
            decision_shadow_no_send: decision_shadow,
            account_observation,
            decisions: session.decision_counts().0,
            decisions_chosen: session.decision_counts().1,
            decisions_unknown: session.decision_counts().2,
            decision_refusals: session.decision_counts().3,
            request_diagnostics: session.request_diagnostic_counts(),
            economic_candidates: session.economic_candidates(),
            trading_sends: driver.as_ref().map_or_else(
                crate::rest::TradingSendCounts::default,
                crate::driver::Driver::trading_send_counts,
            ),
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
    eprintln!("shutdown: finishing diagnostics, elapsed_ms={}",
        shutdown_teardown_started.elapsed().as_millis());
    latency.flush(&runlog);
    watch.observe(&runlog, engine.state(), engine.state().clock_ns);
    alert_watch.observe(&alerts, &engine);
    if let Err(reason) = &report {
        alerts.emit(
            crate::alerts::Kind::ServiceError,
            reason,
            Some(engine.wal_sequence()),
        );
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
    report_incident_failure(engine.state().sequence);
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
    report
}
/// Longest one turn drains ingress before it serves the clock, the driver and
/// the deadlines again.
const MAXIMUM_DRAIN: Duration = Duration::from_millis(50);
/// Longest idle park of the service loop between turns without evidence.
const IDLE_PARK: Duration = Duration::from_millis(5);
/// Shortest interval between two published status snapshots.
const STATUS_INTERVAL: Duration = Duration::from_millis(50);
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
/// Use the preceding run's final Core record to clear an expected shutdown
/// immediately for public-only services, or after full account reconciliation.
/// An unclean ending keeps its halt latched and raises an alert.
fn resume_after_stop(
    config: &ConfigFile,
    last_stop: Option<mm_core::engine::ServiceStop>,
    engine: &mut Engine,
    session: &mut Session,
    runlog: &crate::runlog::RunLog,
    alerts: &crate::alerts::Alerts,
    alert_watch: &mut crate::alerts::Watch,
) -> Result<()> {
    use crate::runlog::{Category, Event as Log, Reason};
    use mm_core::engine::SHUTDOWN_HALT;
    let latched = engine.state().halted.contains(SHUTDOWN_HALT);
    let sequence = engine.wal_sequence();
    // An operator hands a watchdog takeover back by promoting its emergency
    // ledger to this WAL and writing `handback.json` naming the promoted
    // WAL's last record. Consumed once; it only lets the first complete
    // reconciliation clear what the previous process and its takeover left.
    let marker = state_dir(config).join("handback.json");
    if marker.exists() {
        let bytes = std::fs::read(&marker).map_err(|e| format!("{}: {e}", marker.display()))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|_| "handback.json is not JSON")?;
        if value["schema"] != "mm-handback-v1"
            || value["last_sequence"].as_u64().is_none_or(|claimed| {
                engine.state().handback_sequence != Some(claimed)
            })
            || !engine.state().halted.contains(mm_core::engine::WATCHDOG_TAKEOVER_HALT)
        {
            return Err(format!(
                "handback.json does not describe this WAL (last record {sequence}) after a watchdog takeover"
            ));
        }
        alert_watch.expect_initial(mm_core::engine::WATCHDOG_TAKEOVER_HALT);
        let consumed = state_dir(config).join("handback.consumed.json");
        std::fs::rename(&marker, &consumed).map_err(|e| format!("{}: {e}", marker.display()))?;
        runlog.emit(
            Log::new(Category::Process, Reason::ResumeAfterCleanStop)
                .wal_seq(sequence)
                .detail("watchdog takeover handed back; cleared by the first complete reconciliation"),
        );
    }
    match last_stop {
        Some(mm_core::engine::ServiceStop { sequence: stop_sequence, clean: true }) => {
            let public_only = !config.private && config.execution.is_none();
            let mut event = Log::new(Category::Process, Reason::ResumeAfterCleanStop)
                .wal_seq(sequence)
                .value("stop_sequence", stop_sequence);
            if latched && public_only {
                match engine.apply(Event::ClearCleanShutdown { stop_sequence }) {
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
                Some(stop) => format!(
                    "previous run stopped without settling (Core record {})", stop.sequence
                ),
                None => "previous run ended without a stop record (crash, kill or error)".into(),
            };
            // A stop that ended with inventory, an unswept venue or an
            // unresolved request leaves facts only the venue can settle. The
            // first complete reconciliation of this run establishes them
            // (orders, fills, cash and position), after which new risk may
            // resume (§12); until then the halt holds every new risk off.
            let reconciled = config.private || config.execution.is_some();
            let reason = if latched && reconciled {
                session.set_clear_shutdown_on_reconcile(true);
                format!("{reason}; {SHUTDOWN_HALT} cleared by the first complete reconciliation")
            } else if latched {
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
/// Bounded diagnostics share the canonical fact's committed sequence.
fn report_input_fault(
    runlog: &crate::runlog::RunLog,
    alerts: &crate::alerts::Alerts,
    state: &mm_core::engine::State,
    private: bool,
    reason: String,
) {
    use crate::runlog::{Category, Event as Log, Reason};
    runlog.emit(
        Log::new(Category::Connection, Reason::InputFault)
            .stream(private)
            .state_sequence(state.sequence)
            .detail(&reason),
    );
    // The bounded Runlog may recycle this record (the watchdog shares its
    // byte budget after a takeover); the journal keeps the cause.
    eprintln!(
        "input fault ({}) at state {}: {reason}",
        if private { "private" } else { "public" },
        state.sequence
    );
    alerts.fault(&reason);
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
    let wal_seq = engine.wal_sequence();
    let detail = format!("cleared cooldown until {blocked_until_ms} ms: {note}");
    if let Some(runlog) = &config.runlog {
        match crate::runlog::start(runlog, Instant::now(), wall_ns()) {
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
    let wal_seq = engine.wal_sequence();
    if let Some(runlog) = &config.runlog {
        match crate::runlog::start(runlog, Instant::now(), wall_ns()) {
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
    let config: ConfigFile = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if let Some(policy) = &config.model_lifecycle {
        policy.validate()?;
    }
    Ok(config)
}

/// A clean stop requires facts, not elapsed time or a successful cancel HTTP.
pub fn shutdown_is_flat(state: &mm_core::engine::State) -> bool {
    state.session_settled()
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
