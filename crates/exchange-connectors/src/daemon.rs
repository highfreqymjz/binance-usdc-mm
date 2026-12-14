//! Single-writer trading service with bounded ingress and durable canonical facts.
//! Runs observation/recovery ingress; it never synthesizes model or account permits.
use crate::{
    Result,
    execution::Binding,
    session::Session,
    stream,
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

/// What a stream worker hands to the service: a record, or the reason the
/// worker ended (`private`, reason) after its last record.
type Handed = std::result::Result<stream::Record, (bool, String)>;

/// The two streams' ingress queues, taken in receive order (SYSTEM_INVARIANTS:
/// the local receive sequence defines the processing order). Each queue is
/// bounded on its own, so a full public queue never refuses a private
/// record; each keeps its stream's order (one worker per queue). The record
/// taken next is the earlier received of the two queue heads, the private
/// one on a tie. With one head only, a frame the other worker has stamped
/// earlier but not yet handed over (`stream::Options::inflight`) is waited
/// for: it is the next record of that queue. A worker's end is ordered at
/// the moment it was taken off its queue.
struct Ingress {
    /// [public, private].
    queues: [mpsc::Receiver<Handed>; 2],
    /// Each queue's head, taken off the queue but not yet handed out, with
    /// its place in the receive order.
    heads: [Option<(Handed, u64)>; 2],
    /// Queues whose worker is gone and which are empty.
    closed: [bool; 2],
    /// Receive stamps of the frames each worker has read and not yet handed
    /// over (0: none), [public, private].
    inflight: [Arc<std::sync::atomic::AtomicU64>; 2],
    /// The stream workers' clock: `base_ns` plus the time since `origin`.
    origin: Instant,
    base_ns: u64,
    /// Credited as records leave the queues.
    bytes: Arc<IngressBytes>,
}

impl Ingress {
    fn new(
        public: mpsc::Receiver<Handed>,
        private: mpsc::Receiver<Handed>,
        inflight: [Arc<std::sync::atomic::AtomicU64>; 2],
        origin: Instant,
        base_ns: u64,
        bytes: Arc<IngressBytes>,
    ) -> Self {
        Self {
            bytes,
            queues: [public, private],
            heads: [None, None],
            closed: [false, false],
            inflight,
            origin,
            base_ns,
        }
    }

    /// Takes the head of queue `side` off it if none is held.
    fn fill(&mut self, side: usize) {
        if self.heads[side].is_none() && !self.closed[side] {
            match self.queues[side].try_recv() {
                Ok(handed) => {
                    if let Ok(record) = &handed {
                        self.bytes.release(side, record.retained_bytes());
                    }
                    let order = match &handed {
                        Ok(record) => record.receive_ns,
                        Err(_) => self.base_ns.saturating_add(
                            u64::try_from(self.origin.elapsed().as_nanos()).unwrap_or(u64::MAX),
                        ),
                    };
                    self.heads[side] = Some((handed, order));
                }
                Err(mpsc::TryRecvError::Disconnected) => self.closed[side] = true,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    /// The side whose held head is taken next, with private winning a tie,
    /// among the heads already held.
    fn first(&self) -> Option<usize> {
        match (&self.heads[0], &self.heads[1]) {
            (Some((_, public)), Some((_, private))) => Some(if public < private { 0 } else { 1 }),
            (Some(_), None) => Some(0),
            (None, Some(_)) => Some(1),
            (None, None) => None,
        }
    }

    /// The side whose head is taken next, if it may be taken now. The other
    /// worker's stamp is read before its queue is: a frame stamped before
    /// that read is either queued by then or still stamped, and one stamped
    /// after it was received after the held head.
    fn ready(&mut self) -> Option<usize> {
        let stamps = [0, 1].map(|side| self.inflight[side].load(Ordering::SeqCst));
        self.fill(0);
        self.fill(1);
        let side = self.first()?;
        let other = 1 - side;
        let order = self.heads[side].as_ref().map_or(0, |(_, order)| *order);
        let waiting = self.heads[other].is_none()
            && !self.closed[other]
            && stamps[other] != 0
            && stamps[other] < order;
        (!waiting).then_some(side)
    }

    /// Whether a record may be taken now: Disconnected once both workers are
    /// gone and nothing of theirs is left.
    fn poll(&mut self) -> std::result::Result<(), mpsc::TryRecvError> {
        if self.ready().is_some() {
            Ok(())
        } else if self.closed == [true, true] && self.first().is_none() {
            Err(mpsc::TryRecvError::Disconnected)
        } else {
            Err(mpsc::TryRecvError::Empty)
        }
    }

    /// The next record in receive order.
    fn next(&mut self) -> std::result::Result<Handed, mpsc::TryRecvError> {
        self.poll()?;
        let side = self.first().ok_or(mpsc::TryRecvError::Empty)?;
        self.heads[side].take().map(|(handed, _)| handed).ok_or(mpsc::TryRecvError::Empty)
    }

    /// Whether anything of the public stream is still queued.
    fn public_queued(&mut self) -> bool {
        self.fill(0);
        self.heads[0].is_some()
    }

    /// Whether any record is held or queued, whether or not it may be
    /// taken yet.
    fn queued(&mut self) -> bool {
        self.fill(0);
        self.fill(1);
        self.first().is_some()
    }

    /// Place in the receive order of the record taken next among the heads
    /// already held, without taking anything off the queues.
    fn held_receive_ns(&self) -> Option<u64> {
        self.first()
            .and_then(|side| self.heads[side].as_ref().map(|(_, order)| *order))
    }
}

/// Decision notes of this turn into the run log: every record and every
/// refusal, with the chosen candidate's score and the review it is held to.
fn emit_decision_notes(
    runlog: &crate::runlog::RunLog,
    session: &mut Session,
    state: &mm_core::engine::State,
    operating: &mut crate::operating_metrics::OperatingMetrics,
    latency: &mut crate::runlog::Latency,
) {
    use crate::runlog::{Category, Event as Log, Reason};
    use serde_json::json;
    // What a note says of an empty side holds for the orders it was applied
    // to: read them first, then the notes, in order of application.
    let review_due = session.decision_due_since().is_some();
    let mut observed = false;
    for note in session.take_decision_notes() {
        if !std::mem::replace(&mut observed, true) {
            operating.observe(state, note.now_ns, review_due, None, latency);
        }
        operating.note_decision(&note, latency);
        let log = |reason| Log::new(Category::Model, reason).wal_seq(note.wal_sequence).state_sequence(note.sequence);
        match &note.record {
            Some(record) => {
                let chosen = record.decision.chosen();
                let baseline = &record.decision.evaluated[record.decision.baseline];
                let diagnostic = json!({
                    "engine_sequence": note.sequence,
                    "now_ns": note.now_ns,
                    "trigger": note.trigger,
                    "elapsed_ns": note.elapsed_ns,
                    "cut_ns": note.cut_ns,
                    "ingress_receive_ns": note.ingress_receive_ns,
                    "applied_at_ns": note.applied_at_ns,
                    "due_ns": note.due_ns,
                    "live_scan": record.decision.live_scan,
                    "model_sha256": record.decision.model_sha256,
                    "basis_sha256": record.decision.basis_sha256,
                    "choice": record.decision.choice,
                    "chosen": chosen.map(|c| json!({
                        "label": c.candidate.label(),
                        "action": c.candidate.kind,
                        "score": c.score,
                        "elapsed_seconds": c.elapsed_seconds,
                    })),
                    "baseline_score": baseline.score,
                    "candidates": record.decision.candidate_count(),
                    "omissions": record.decision.omitted_count(),
                    // Why candidates were left out, bounded: the reason a
                    // decision sends nothing is otherwise unrecorded.
                    "omission_reasons": record.decision.omissions.iter().take(4)
                        .map(|omission| json!([
                            omission.label(),
                            omission.reason().chars().take(200).collect::<String>()
                        ]))
                        .collect::<Vec<_>>(),
                    "horizon_seconds": record.decision.review_ns.saturating_sub(record.decision.now_ns) as f64 / 1e9,
                    "review_ns": record.review_ns,
                    "prepared_commands": record.plan.commands.len(),
                    "prepared_command_ids": record.plan.commands.iter().map(|command| command.id).collect::<Vec<_>>(),
                    "certificate": record.certificate,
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
                            "cut_ns": note.cut_ns,
                            "ingress_receive_ns": note.ingress_receive_ns,
                            "superseded": note.superseded,
                            "elapsed_ns": note.elapsed_ns,
                            "refusal": note.refusal,
                        })),
                );
            }
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigFile {
    /// The Trader learns from its committed records and installs the
    /// releases of its background solver.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_lifecycle: Option<crate::model_lifecycle::Policy>,
    /// Public market learning inside the Trader: the committed public
    /// records keep a market model candidate. It needs and grants no
    /// economic scope and installs no model independently of
    /// `model_lifecycle`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub public_learning: Option<crate::model_lifecycle::public_learner::PublicLearning>,
    /// The key type the ordinary command connection (ws-fapi) signs with.
    pub command_key: crate::auth::CommandKey,
    /// Disk-derived WAL budget generated for this instance.
    pub maximum_core_wal_bytes: u64,
    /// `strict` (default) refuses a WAL with an incomplete final record;
    /// `repair_torn` quarantines and drops that one record on resume.
    #[serde(default)]
    pub wal_tail_policy: TailPolicy,
    /// Rotate the core WAL into segment files of about this size. With
    /// checkpoints, sealed segments covered by verified recovery and consumer
    /// watermarks are deleted and leave the byte budget; without rotation nothing can be
    /// reclaimed. None (default): one file.
    #[serde(default)]
    pub core_wal_segment_bytes: Option<u64>,
    #[serde(default)]
    pub control_socket: Option<PathBuf>,
    /// Read-only status socket (`<instance>/status.sock`). Absent: no status
    /// endpoint is served; `exchange-connectors status --socket` cannot connect.
    #[serde(default)]
    pub status_socket: Option<PathBuf>,
    pub execution: crate::driver::Config,
    /// Discardable diagnostics log; never read back, never part of recovery.
    #[serde(default)]
    pub runlog: Option<crate::runlog::Config>,
    /// The SHA-256 of the file bytes this configuration was approved and
    /// loaded as (`load_approved`); not part of the file.
    #[serde(skip)]
    pub approved_config_sha256: Option<String>,
    pub binding: Binding,
    pub core: Config,
    pub core_wal: PathBuf,
    pub stop_file: PathBuf,
    pub maximum_record_bytes: usize,
    /// One request's completion bound (HTTP timeout): derived, the
    /// execution's admission bound (`derive_network_timing`).
    #[serde(skip)]
    pub timeout_ms: u64,
    /// Interval between client WebSocket pings; on a quiet market the pong is
    /// the only evidence that the connection is alive. Derived
    /// (`derive_network_timing`), never configured.
    #[serde(skip)]
    pub ping_interval_ms: u64,
    /// A connection without any inbound frame for this long is dead:
    /// derived, one ping interval and one request completion bound.
    #[serde(skip)]
    pub silence_timeout_ms: u64,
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
/// A public connection whose next record cannot be queued is overloaded: that
/// record and whatever the connection delivers after it are not observed.
/// The records it queued before are facts and are applied and journaled
/// like any other (a burst merges the economic reviews between them, never
/// the facts). Where they end, the gap is declared: the book is invalid
/// (the gate admits no new risk on it, the model is unavailable and resting
/// quotes fall to its cancel policy), the account recovery starts over as
/// after any public disconnect (account health is bound to the book epoch),
/// and the worker subscribes afresh from a snapshot, whose request the
/// broker admits against the request budget. Decisions resume only on the
/// fresh book. How long a queued record waited is reported, not a reason to
/// discard it: the Core's own market-age bounds decide what a decision may
/// use. An overload is a degraded market view, not a fault of the account:
/// it never stops the service. This is the book-invalid reason it records.
/// Private evidence cannot be lost: a private overload always stops the
/// service.
pub const PUBLIC_OVERLOAD_HALT: &str = "public_ingress_overload";
/// Book invalidation (and evidence fault) once the core WAL can no longer
/// record public observations: public observation stops for this run.
pub const PUBLIC_WAL_RESERVE: &str = "core_wal_reserve_reached";
/// The two stream queues' bytes against one measured budget, frozen once
/// per observation (adding the current backlog back at every admission
/// would grant the same free bytes again).
///
/// Private evidence cannot be shed (its overload stops the service);
/// public evidence can (its overload declares a gap). So the private queue
/// may take all of the budget the queues do not hold, and the public queue
/// only what is left after keeping the private queue's measured peak
/// backlog free for it. No fixed split: the reserve is the private
/// stream's own observed demand in this process. Under a measured memory
/// shortage the queues are granted nothing new, except that the private
/// queue keeps its own measured peak: memory it has already held without
/// harm, whose refusal would stop the service (Tokyo 12-13 05:37, a
/// pressure reading zeroed the budget and refused a private record).
pub struct IngressBytes {
    budget: std::sync::Mutex<IngressBudget>,
}

#[derive(Default)]
struct IngressBudget {
    used: [u64; 2],
    generation: u64,
    total: u64,
    /// The most bytes the private queue has held at once.
    private_peak: u64,
}

const PRIVATE: usize = 1;

impl IngressBytes {
    pub fn new() -> Result<Self> {
        crate::model_lifecycle::resource_pressure::start_observer();
        Ok(Self { budget: Default::default() })
    }

    /// A stale reading leaves the last entitlement unchanged. A measured
    /// shortage grants no bytes.
    pub fn admit(&self, side: usize, bytes: u64) -> bool {
        let mut budget = self.budget.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = budget.used[0].saturating_add(budget.used[1]);
        if let Some((generation, room)) = crate::model_lifecycle::resource_pressure::ingress_memory()
            && (generation == 0 || budget.generation != generation)
        {
            budget.generation = generation;
            budget.total = if room == 0 { 0 } else { held.saturating_add(room) };
        }
        let free = budget.total.saturating_sub(held);
        let room = if side == PRIVATE {
            free.max(budget.private_peak.saturating_sub(budget.used[PRIVATE]))
        } else {
            free.saturating_sub(budget.private_peak.saturating_sub(budget.used[PRIVATE]))
        };
        if bytes > room {
            return false;
        }
        budget.used[side] += bytes;
        if side == PRIVATE {
            budget.private_peak = budget.private_peak.max(budget.used[PRIVATE]);
        }
        true
    }

    /// The budget as the last refusal saw it, for the overload fault.
    pub fn describe(&self) -> String {
        let budget = self.budget.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        format!(
            "ingress budget {} bytes at observation {}, public queue {} bytes, private queue {} bytes, private peak {} bytes",
            budget.total, budget.generation, budget.used[0], budget.used[PRIVATE], budget.private_peak,
        )
    }

    pub fn release(&self, side: usize, bytes: u64) {
        let mut budget = self.budget.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        budget.used[side] = budget.used[side].saturating_sub(bytes);
    }
}
/// Capacity of the broker's request queue: every permit sends at most an
/// authorization and a completion, and each live permit holds at least one
/// unit of some request dimension in one of the two windows a short request
/// can touch, so the venue's own capacities bound the queued messages.
fn broker_queue_capacity(requests: &mm_core::request_budget::ManagedRequests) -> Result<usize> {
    let units = requests.budget.limits.values()
        .try_fold(0u64, |total, limit| total.checked_add(limit.capacity))
        .and_then(|units| units.checked_mul(2 * 2))
        .ok_or("request capacity overflow")?;
    usize::try_from(units).map_err(|_| "request capacity overflow".into())
}
/// With execution, the longest account health lifetime
/// (`execution.recovery.health_ttl_ms`).
pub const MAXIMUM_EXECUTION_HEALTH_TTL_MS: u64 = 5_000;
/// Market freshness of a service that can hold orders: account health's
/// lifetime is bounded, and a released model's market age is bounded.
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
pub fn validate_execution_freshness(execution: &crate::driver::Config) -> Result<()> {
    let health_ttl_ms = execution.recovery.health_ttl_ms;
    if health_ttl_ms > MAXIMUM_EXECUTION_HEALTH_TTL_MS {
        return Err(format!(
            "execution.recovery.health_ttl_ms ({health_ttl_ms}) exceeds \
             {MAXIMUM_EXECUTION_HEALTH_TTL_MS} ms: it bounds how long account health \
             stays valid"
        ));
    }
    // Market facts carry their own per-source validity in Core (the Mark's
    // publication continuity, depth transport health): no shared age.
    Ok(())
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
/// - A light refresh (`auto_recovery::LIGHT_QUERIES_PER_REFRESH` queries) starts at
///   most once per `refresh_ms`, a full cycle (without the commission read)
///   at most once per `full_spacing_ms` and the commission read at most
///   once per `commission_refresh_ms`. With the deadman renewals they must
///   leave every configured budget dimension they are charged to its
///   standing reserve (`binance_request_load::standing_reserve`: the
///   bounded protective continuation and the command connection's cancels,
///   identity checks and setup); a cycle that waits for budget runs past
///   `maximum_cycle_ms` and is abandoned.
/// - The same load, at the venue's documented per-endpoint costs, leaves the
///   Binance USD-M request-weight pool the same reserve (`binance_request_load::check`):
///   the configured budget charges every read the same `query` cost, the
///   venue does not.
/// The admission bound split by responsibility (review P0 on #882):
/// `admission = network + decision + durable/handoff`. The decision share is
/// the decision SLO (`resource_pressure::DECISION_SLO_NS`, final design §7),
/// the durable record and worker hand-off share is
/// `rest::DELIVERY_SCHEDULING_MARGIN_MS`, and the network timeout is what
/// remains. An admission bound leaving no positive network share is refused;
/// the event thread's decision budget is exactly the decision share
/// (`driver::Driver::with_claim`).
pub fn network_timeout_ms(admission_ms: u64) -> Result<u64> {
    let decision = crate::model_lifecycle::resource_pressure::DECISION_SLO_NS.div_ceil(1_000_000);
    admission_ms.checked_sub(decision)
        .and_then(|rest| rest.checked_sub(crate::rest::DELIVERY_SCHEDULING_MARGIN_MS))
        .filter(|network| *network > 0)
        .ok_or_else(|| format!(
            "execution.maximum_admission_ms ({admission_ms}) leaves no network time after the \
             decision share ({decision} ms) and the durable/hand-off share \
             ({} ms)", crate::rest::DELIVERY_SCHEDULING_MARGIN_MS))
}
/// The one network timing contract (closeout contract §3.3), derived from
/// the configured admission, health and cycle bounds, the venue's routes and
/// the request budget's official limits; nothing about it is configured.
///
/// - A request's network share of its admission bound (`network_timeout_ms`).
/// - The light refresh period `r` and the ping interval `p` share one slack:
///   a deadman renewal admitted late in a refresh period completes within
///   health only if `r + p ≤ S = health_ttl_ms − 2 × maximum_cycle_ms −
///   2 × maximum_admission_ms − 1` (`validate_execution_timing`). Of the
///   splits, the one spending the least of the official budgets is taken:
///   a refresh every `r` uses `a / r` of the weight pool most loaded by it
///   (`a` = its cost × window / allowance), the pings on all `links` use
///   `b / p` of the WebSocket message window, and `a / r + b / p` with
///   `r + p = S` is least at `p = S √b / (√a + √b)`. The ping stays below
///   the recovery cycle (a recovery commit waits for a heartbeat), below
///   the feed health and within Binance's one-minute ping limit; its
///   message load must fit the message window.
/// - A connection is silent after one ping interval and one request
///   completion bound without a frame (`silence_timeout_ms = p + timeout`).
pub fn derive_network_timing(config: &mut ConfigFile) -> Result<()> {
    let admission = config.execution.maximum_admission_ms;
    config.timeout_ms = network_timeout_ms(admission)?;
    let recovery = &config.execution.recovery;
    let slack = recovery.health_ttl_ms
        .checked_sub(recovery.maximum_cycle_ms.checked_mul(2).ok_or("cycle overflow")?)
        .and_then(|rest| rest.checked_sub(admission.checked_mul(2)?))
        .and_then(|rest| rest.checked_sub(1))
        .filter(|rest| *rest >= 2)
        .ok_or_else(|| format!(
            "execution.recovery.health_ttl_ms ({}) leaves no light refresh or ping after \
             2 × maximum_cycle_ms ({}) + 2 × maximum_admission_ms ({admission})",
            recovery.health_ttl_ms, recovery.maximum_cycle_ms))?;
    let core = &config.core;
    let binding = &config.binding;
    let links = u64::try_from(binding.venue
        .public_websocket_routes(&binding.contract.identity.instrument)?.len())
        .map_err(|_| "route count overflow")?
        .checked_add(1).ok_or("route count overflow")?;
    let reserve = crate::binance_request_load::standing_reserve(core, &core.requests, 2)?;
    let pools = crate::binance_request_load::pools_from_limits(&core.requests.budget.limits, &reserve)?;
    let light = crate::binance_request_load::cost(crate::binance_request_load::Work::Light,
        *pools.first().ok_or("no request-weight pool to size the light refresh on")?);
    let a = pools.iter().map(|pool| {
        let allowed = crate::binance_request_load::background_allowance(pool.capacity, pool.reserved);
        light as f64 * pool.window_ms as f64 / allowed.max(1) as f64
    }).fold(0.0_f64, f64::max);
    let dimension = "ws-message-local";
    let messages = core.requests.budget.limits.get(dimension)
        .ok_or("the WebSocket message window (ws-message-local) is not in the request budget")?;
    let each = core.requests.command_costs.get(mm_core::service::Kind::WsMessage.cost_key())
        .and_then(|costs| costs.get(dimension)).copied()
        .ok_or("missing WebSocket message cost")?;
    let per_ping = links.checked_mul(each).ok_or("ping cost overflow")?;
    let b = per_ping as f64 * messages.window_ms as f64 / messages.capacity.max(1) as f64;
    let share = if a + b > 0.0 { b.sqrt() / (a.sqrt() + b.sqrt()) } else { 0.5 };
    let ping = ((slack as f64 * share).floor() as u64).clamp(1, slack - 1)
        .min(recovery.maximum_cycle_ms.saturating_sub(1))
        .min(core.safety_policy.health_ttl_ms.saturating_sub(1))
        .min(BINANCE_MAXIMUM_PING_INTERVAL_MS);
    if ping == 0 {
        return Err("execution.recovery.maximum_cycle_ms and the feed health leave no ping interval".into());
    }
    let pings = (messages.window_ms / ping).saturating_add(1).saturating_mul(per_ping);
    if pings > messages.capacity {
        return Err(format!(
            "pings every {ping} ms on {links} links take {pings} of {dimension}'s {} per {} ms",
            messages.capacity, messages.window_ms));
    }
    config.ping_interval_ms = ping;
    config.silence_timeout_ms = ping.checked_add(config.timeout_ms).ok_or("silence overflow")?;
    Ok(())
}
/// The recovery cadence, derived from the configured health and cycle
/// bounds, the network timing and the request budget (closeout contract
/// §3.6: reconciliation is event-driven, its periodic floor follows its
/// evidence validity, never a configured period):
///
/// - light refreshes: `refresh_ms`, the longest period for which a deadman
///   renewal admitted late in it still completes within health
///   (`health_ttl_ms − 2 × maximum_cycle_ms − ping − 2 × admission − 1`,
///   the timing rule of `validate_execution_timing`);
/// - full cycles due `full_valid_ms − health_ttl_ms` after the last clean
///   one (the last light refresh before it grants its whole health);
/// - the commission rate re-read at the full evidence validity;
/// - full cycles spaced by the shortest period whose load passes every
///   request-budget check: the load falls as the spacing grows, so the
///   shortest passing spacing is found by bisection.
pub fn derive_recovery_cadence(config: &mut ConfigFile) -> Result<()> {
    let ping = config.ping_interval_ms;
    let admission = config.execution.maximum_admission_ms;
    let recovery = &mut config.execution.recovery;
    let slack = recovery.maximum_cycle_ms.checked_mul(2)
        .and_then(|cycles| cycles.checked_add(ping))
        .and_then(|used| used.checked_add(admission.checked_mul(2)?))
        .and_then(|used| used.checked_add(1))
        .ok_or("recovery timing overflow")?;
    recovery.refresh_ms = recovery.health_ttl_ms.checked_sub(slack).filter(|refresh| *refresh > 0)
        .ok_or_else(|| format!(
            "execution.recovery.health_ttl_ms ({}) leaves no light refresh period after \
             2 × maximum_cycle_ms ({}) + ping ({ping}) + 2 × maximum_admission_ms ({admission})",
            recovery.health_ttl_ms, recovery.maximum_cycle_ms))?;
    let light = &mut recovery.light;
    light.full_refresh_ms = light.full_valid_ms.checked_sub(recovery.health_ttl_ms)
        .filter(|due| *due > 0)
        .ok_or("execution.recovery.light.full_valid_ms must exceed recovery.health_ttl_ms")?;
    light.commission_refresh_ms = light.full_valid_ms;
    let lower = recovery.refresh_ms.max(recovery.maximum_cycle_ms).saturating_add(1);
    let upper = light.full_refresh_ms;
    let fits = |config: &ConfigFile, spacing: u64| -> Result<()> {
        let mut trial = config.clone();
        trial.execution.recovery.light.full_spacing_ms = spacing;
        trial.execution.recovery.validate()?;
        validate_execution_timing(&trial, &trial.execution)
    };
    if lower > upper {
        return Err(format!(
            "execution.recovery: full cycles cannot be spaced above the light refresh and \
             cycle bounds ({lower} ms) and below their due time ({upper} ms)"));
    }
    fits(config, upper)?;
    let (mut low, mut high) = (lower, upper);
    while low < high {
        let middle = low + (high - low) / 2;
        if fits(config, middle).is_ok() { high = middle } else { low = middle + 1 }
    }
    config.execution.recovery.light.full_spacing_ms = high;
    Ok(())
}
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
    let interval = Some(core.safety_policy.renewal_interval_ms());
    // Startup checks the minimum scope of one prospective order per side.
    // Recovery and the driver recalculate it from the recovered obligations.
    let reserve = crate::binance_request_load::standing_reserve(core, &core.requests, 2)?;
    let pools = crate::binance_request_load::pools_from_limits(&core.requests.budget.limits, &reserve)?;
    crate::binance_request_load::check_scheduler(&config.binding, recovery, interval, &pools)?;
    crate::binance_request_load::check_ws_light(recovery, &core.requests.budget.limits, &reserve)?;
    // (what, queries each, period): the cycles that start at most once per
    // period.
    let binding = &config.binding;
    let full = crate::auto_recovery::FULL_QUERIES_WITHOUT_COMMISSION;
    let commission = u64::from(crate::auto_recovery::reads_commission(binding));
    use crate::binance_request_load::{Work, work_cost_with_floor};
    let light = &recovery.light;
    let cycles: Vec<(&str, u64, u64, Vec<Work>)> = vec![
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
    ];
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
        let reserved = reserve.get(dimension).copied().unwrap_or(0);
        let allowed = crate::binance_request_load::background_allowance(limit.capacity, reserved);
        if load > allowed {
            return Err(format!(
                "execution.recovery.refresh_ms ({}) against budget {dimension} ({} per {} ms): \
                 {} and {renewals} deadman renewals ({deadman}) take {load}, more than the \
                 {allowed} left after the standing reserve ({reserved})",
                recovery.refresh_ms,
                limit.capacity,
                limit.window_ms,
                parts.join(", ")
            ));
        }
    }
    Ok(())
}
/// A private user-data event's exchange event time → its local receipt
/// (#408 私有回报延迟), as [lower, upper] ns: the exchange time is placed on
/// the local monotonic clock by the server clock proof in force
/// (`AuthorityObservation::exchange_transaction_time_range`, which also
/// caps it at the receipt). None without a valid, unfaulted proof covering
/// the receipt: the two clocks are never mixed without one.
fn private_report_delay_ns(state: &mm_core::engine::State, event_ms: u64, receive_ns: u64) -> Option<[u64; 2]> {
    const ENDPOINT: &str = "/fapi/v1/time";
    if state.authority_faults.contains_key(ENDPOINT) {
        return None;
    }
    let (lower, upper) = state.authority_sources.get(ENDPOINT)?
        .exchange_transaction_time_range(event_ms, receive_ns)?;
    Some([receive_ns.checked_sub(upper)?, receive_ns.checked_sub(lower)?])
}
/// Binance closes a connection that sends no ping for a minute.
const BINANCE_MAXIMUM_PING_INTERVAL_MS: u64 = 60_000;
#[derive(Serialize)]
pub struct Report {
    pub environment: crate::Environment,
    pub deployment: String,
    /// Incomplete final Core records dropped on resume.
    pub repaired_tails: Vec<TornTail>,
    pub clean_shutdown: bool,
    pub decisions: u64,
    pub decisions_chosen: u64,
    pub decisions_unknown: u64,
    pub decision_refusals: u64,
    pub trading_sends: crate::rest::TradingSendCounts,
    pub economic_candidates: u64,
    /// Maximum receive-to-apply lag sampled on admitted ingress.
    pub maximum_ingress_lag_ns: u64,
    pub peak_rss_bytes: Option<u64>,
    pub records: u64,
    pub failures: u64,
    /// Public records not journaled: the queued backlog read across a clock
    /// jump (its receive stamps are not arrival times), and every public
    /// record once the core WAL reached its safety reserve.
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
        (self.maximum_core_wal_bytes / 8, self.maximum_core_wal_bytes / 16)
    }
    pub fn default_stream_tuning() -> stream::Tuning {
        stream::Tuning::default()
    }
    /// The stream worker's liveness bounds from this configuration.
    pub fn stream_tuning(&self) -> stream::Tuning {
        stream::Tuning {
            ping_interval: Duration::from_millis(self.ping_interval_ms),
            silence_timeout: Duration::from_millis(self.silence_timeout_ms),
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
        // The feed health must outlast the Mark stream's continuity bound,
        // or a stream on time would read as dead between publications.
        let continuity = mm_core::facts::MARK_CONTINUITY_NS / 1_000_000;
        if ttl < continuity {
            return Err(format!(
                "core.safety_policy.health_ttl_ms ({ttl}) is below the Mark stream's \
                 continuity bound ({continuity} ms)"
            ));
        }
        Ok(())
    }
    pub fn validate_execution_start(&self) -> Result<()> {
        self.validate()?;
        self.validate_execution_scope()?;
        mm_core::engine::State::new(self.core.clone())?;
        Ok(())
    }

    fn validate_execution_scope(&self) -> Result<()> {
        if self.binding.contract.identity.instrument == "SOLUSDC"
            && self.binding.contract.account_policy.leverage != 5
        {
            return Err("SOLUSDC live execution requires 5x leverage".into());
        }
        if self.execution.emergency_only
            || self.control_socket.is_none()
            || self.runlog.is_none()
            || self.core.mandate.operating.is_none()
        {
            return Err("execution requires a primary sender, private evidence, a control socket, a runlog and an operating mandate".into());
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
        let (soft, _) = self.core_wal_reserves();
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
        if let Some(policy) = CheckpointConfig::default().policy() {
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
            public.spec(&self.core.contract.limits)?;
        }
        if let Some(policy) = &self.model_lifecycle {
            policy.validate()?;
            self.public_learning
                .as_ref()
                .ok_or("model lifecycle requires the public learning policy")?;
        }
        // A service that can hold orders must be able to leave; refuse to
        // start rather than discover the missing capability in an emergency.
        let execution = &self.execution;
        self.core.contract.validate_safe_exit()?;
        deadman_request_load(&self.core)?;
        if !execution.emergency_only && self.model_lifecycle.is_none() {
            return Err("execution that may quote requires the economic model lifecycle".into());
        }
        validate_execution_freshness(execution)?;
        execution.recovery.validate()?;
        validate_execution_timing(self, execution)?;
        if mm_core::joint::controller::fingerprint(&self.core.contract)?
            != mm_core::joint::controller::fingerprint(&self.binding.contract)?
            || self.maximum_record_bytes == 0
            || self.timeout_ms == 0
            || self.maximum_core_wal_bytes < self.maximum_record_bytes as u64
            || self.stop_file == self.core_wal
        {
            return Err("invalid service identity/resources/paths".into());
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
/// A finite duration stops the service after the interval. None runs until stop_file appears.
pub fn run(config: ConfigFile, resume: bool, duration: Option<Duration>) -> Result<Report> {
    config.validate_execution_scope()?;
    // Sibling deployments share the account/IP request scopes and may see the same
    // available collateral. Keep the lock for the entire ordinary sender lifetime.
    let instance = state_dir(&config).canonicalize().map_err(|error| error.to_string())?;
    let root = instance.parent().ok_or("Live instance has no state root")?;
    let sender_slot = std::fs::File::open(root).map_err(|error| error.to_string())?;
    sender_slot.try_lock().map_err(|error| format!("cannot acquire the single Live sender slot: {error}"))?;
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
        None,
        &wall_ns,
        Some(crate::signals::requested()),
        VenueIo::production(),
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
/// Whether emergency exit has work to plan/send or a reduction-authorized
/// residual position that still needs an exit attempt at `now_ns`.
pub fn exit_work_pending(state: &mm_core::engine::State, now_ns: u64) -> Result<bool> {
    if state
        .commands
        .keys()
        .any(|id| state.safety_sendable(*id, now_ns))
    {
        return Ok(true);
    }
    let next = state.next_command_id()?;
    Ok(state.exit_plan(now_ns, next)?.is_some_and(|(exit, plan)| {
        !plan.commands.is_empty()
            || (exit.tier >= mm_core::engine::ExitTier::Reduce && exit.residual_position != 0)
    }))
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
) -> Result<Report> {
    use crate::runlog::{Category, Event as Log, Reason, Stage};
    config.validate()?;
    // Decided before any thread is spawned: every thread inherits the CPUs
    // off the event core; the event thread takes its core when its loop
    // starts (`placement`).
    crate::model_lifecycle::placement::begin();
    let execution = &config.execution;
    let watchdog_configuration_hash = crate::watchdog::configuration_hash(&config)?;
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
    // The watchdog checks for a stale stop file before waiting for its
    // lease. A stop arriving during its takeover is a live shutdown request.
    if config.stop_file.exists() && !(execution.emergency_only && claimed.is_some()) {
        return Err("remove existing stop file before starting service".into());
    }
    // Before WALs are created and before any worker can resolve or connect.
    crate::network::arm(&state_dir(&config))?;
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
    engine.set_journal_segment_bytes(config.core_wal_segment_bytes)?;
    engine.set_checkpoint_policy(CheckpointConfig::default().policy())?;
    engine.fit_journal_to_disk(config.maximum_core_wal_bytes)?;
    config.binding.bind_engine(&mut engine)?;
    // What this run is, before anything it decides or books (final design
    // §6.2 身份与发布: traceable to the source, build and configuration).
    engine.apply(Event::ServiceIdentity {
        source_commit: crate::SOURCE_COMMIT.to_owned(),
        source_clean: crate::SOURCE_CLEAN,
        approved_config_sha256: config
            .approved_config_sha256
            .clone()
            .ok_or("the service runs only a configuration loaded by its approved SHA-256")?,
    })?;
    // Resume reconstructs Config from the WAL. Admit a newly supplied
    // report before the first reconciliation opens the next period.
    // Missing or mismatched optional evidence disables only volume ranking.
    if resume && !execution.emergency_only {
        let state = engine.state();
        let current = state.config.volume_progress.as_ref();
        let proposed = config.core.volume_progress.as_ref().filter(|p| {
            p.matches_close(state) || (state.operating_ledger.closing.is_none() && current == Some(*p))
        });
        if proposed != current {
            engine.apply(Event::VolumeProgress(proposed.cloned()))?;
        }
    }
    engine.set_group_commit(Some(GroupCommit::default()))?;
    // Learning observes every record from here on; the statistics are first
    // formed through the head just committed.
    // An emergency takeover never waits on a statistics rebuild.
    let learning = if config.model_lifecycle.is_some() && !execution.emergency_only {
        Some(crate::model_lifecycle::host::Host::start(Arc::new(config.clone()), &mut engine)?)
    } else {
        None
    };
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
    session.defer_economic_review();
    let mut lifecycle = if let Some(policy) = &config.model_lifecycle {
        let mut lifecycle = crate::model_lifecycle::Lifecycle::start(
            policy.clone(),
            &config.binding,
            &state_dir(&config),
            learning,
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
    let model_status = match (engine.state().model.as_ref(), &lifecycle) {
        (Some(model), _) => format!(
            "ModelConfigured {}; decisions require a control snapshot and current facts",
            model.sha256()?
        ),
        (None, Some(_)) => {
            "ModelWarming: the model lifecycle installs the learning host's release".to_string()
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
        ],
    );
    let mut incident_failure_reported = false;
    let mut report_incident_failure = |sequence| {
        if !incident_failure_reported && runlog.persistence_errors() > 0 {
            incident_failure_reported = true;
            let reason = "runlog diagnostics are incomplete";
            eprintln!("{reason} at {sequence}");
        }
    };
    if resume {
        resume_after_stop(
            &config,
            last_stop,
            &mut engine,
            &mut session,
            &runlog,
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
    let mut operating =
        crate::operating_metrics::OperatingMetrics::new(engine.state(), base_ns, &runlog);
    // The operating status is a diagnostic copy: rebuilt once a second, as
    // often as `status.json` is written, not at every status publication.
    let mut operating_status: Option<(Instant, Arc<crate::operating_metrics::OperatingStatus>)> = None;
    // Start of the previous driver tick (`Stage::DriverGap`).
    let mut last_driver_tick: Option<Instant> = None;
    watch.observe(&runlog, engine.state(), base_ns);
    // Read-only status for operators (final design §15.7): a Core snapshot
    // written atomically at most once a second, by its own thread from the
    // snapshot the loop publishes; readers never touch the process or its
    // control socket.
    let status_path = state_dir(&config).join("status.json");
    // The checkpoint being encoded and written off the single writer: its
    // result, when it began, and the writer's own time spent beginning it.
    let mut checkpoint_job: Option<(
        std::sync::mpsc::Receiver<Result<mm_core::engine::CheckpointFile>>,
        Instant,
        std::time::Duration,
        Option<std::sync::MutexGuard<'static, ()>>,
    )> = None;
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
    let status_shared: crate::status_server::Shared = Arc::new(Mutex::new(None));
    let status_socket = config
        .status_socket
        .as_ref()
        .map(|p| crate::status_server::StatusServer::bind(p, status_shared.clone()))
        .transpose()?;
    let status_stop = Arc::new(AtomicBool::new(false));
    let _status_file = crate::status_server::spawn_file_writer(
        status_shared.clone(), status_path, status_stop.clone(),
    )
    .map_err(|e| format!("status file thread: {e}"))?;
    let _status_worker = status_socket
        .map(|s| crate::status_server::spawn_worker(s, status_stop.clone()))
        .transpose()
        .map_err(|e| e.to_string())?;
    // Nothing may reach the venue during a persisted rate-limit cooldown,
    // and the driver's startup requests are outside the request budget.
    crate::driver::refuse_while_cooling_down(
        engine.state().requests.budget.blocked_until_ms,
        wall() / 1_000_000,
        crate::clock_check::uncertainty_ms(engine.state()),
    )?;
    // A stop file or signal received during startup is taken at every
    // remaining startup step, not only
    // once the service loop runs: from the first step that sees it no venue
    // link is built, no startup request sent and no stream connected, and
    // the loop goes straight to the controlled stop (`shutdown_requested`,
    // `Stopped`). WAL replay above is not interrupted; the flag is read
    // right after it.
    let startup_stop = || {
        stop_requested.is_some_and(|s| s.load(Ordering::SeqCst)) || config.stop_file.exists()
    };
    let mut startup_interrupted = startup_stop();
    let mut driver = (!startup_interrupted)
        .then(|| {
            let link = io.link(
                &config.binding,
                Duration::from_millis(config.timeout_ms),
                config.maximum_record_bytes,
            )?;
            crate::driver::Driver::with_claim(
                execution.clone(),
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
    let public_gate = Arc::new(AtomicBool::new(false));
    let private_gate = Arc::new(AtomicBool::new(false));
    let (budget_tx, budget_rx) = mpsc::sync_channel(broker_queue_capacity(&engine.state().requests)?);
    // A full admission queue must never discard a throttle. Each permit
    // produces at most one completion. Drain those before new admissions.
    let (completed_tx, completed_rx) = mpsc::channel();
    let broker = crate::broker::Broker::new(
        budget_tx, completed_tx,
        Duration::from_millis(config.timeout_ms),
        &engine.state().requests,
    );
    let stop = Arc::new(AtomicBool::new(false));
    // One bounded queue per stream, so a full public queue never refuses a
    // private record; the two are taken in receive order (`Ingress`).
    let ingress_bytes = Arc::new(IngressBytes::new()?);
    let (tx_public, rx_public) = mpsc::channel();
    let (tx_private, rx_private) = mpsc::channel();
    // Receive stamps read by the public and private stream workers and not
    // yet handed to this thread (see `stream::Options::inflight`).
    let inflight = [
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
    ];
    let mut ingress = Ingress::new(rx_public, rx_private, inflight.clone(), origin, base_ns, ingress_bytes.clone());
    // What ends this thread's idle park (#409 K0): a queued stream record,
    // a finished decision, a durable order attempt, a venue response.
    let service_waker = crate::wake::Waker::current();
    session.bind_waker(service_waker.clone());
    session.bind_service_clock(origin, base_ns);
    if let Some(driver) = &mut driver {
        driver.set_waker(service_waker.clone());
        // The ordinary command connection: its setup requests (handshake,
        // logon) are admitted by the broker as protection.
        let setup_broker = broker.clone();
        let setup_budget: crate::network::command::SetupBudget = Arc::new(move |request| {
            let kind = match request {
                crate::network::command::SetupRequest::Handshake => mm_core::service::Kind::WsCommandHandshake,
                crate::network::command::SetupRequest::SessionLogon => mm_core::service::Kind::WsCommandLogon,
            };
            let permit = setup_broker.authorize(kind)?;
            permit.check()?;
            Ok(permit)
        });
        // Without a command connection the Trader still runs: ordinary
        // commands are not admitted, protection keeps its REST path.
        let started = crate::auth::command_signing(config.binding.venue, config.command_key)
            .and_then(|signing| driver.start_command_connection(
                signing,
                crate::network::command::ConnectPolicy {
                    timeout: Duration::from_millis(config.timeout_ms),
                    max_message: config.maximum_record_bytes,
                },
                service_waker.clone(),
                setup_budget,
            ));
        if let Err(reason) = started {
            driver.command_connection_unavailable(reason);
        }
    }
    engine.set_journal_durable_waker({
        let waker = service_waker.clone();
        Arc::new(move || waker.wake())
    });
    let mut workers = Vec::new();
    let restart_public = stream::Restart::default();
    let restart_private = stream::Restart::default();
    // Connections whose next record could not be queued: set by the workers.
    let overload_public = stream::Restart::default();
    let overload_private = stream::Restart::default();
    // Overloaded connections whose gap the service has declared: a worker
    // reconnects after an overload only once its gap is declared.
    let declared_public = stream::Restart::default();
    let declared_private = stream::Restart::default();
    // Immediate private pings requested by the account recovery.
    let private_ping = stream::PingNow::new();
    session.bind_private_ping(private_ping.clone());
    // The contract the stream workers decode frames for.
    let stream_binding = Arc::new(config.binding.clone());
    for private in [false, true] {
        startup_interrupted |= startup_stop();
        if startup_interrupted {
            continue;
        }
        let tx = if private { tx_private.clone() } else { tx_public.clone() };
        let bytes = ingress_bytes.clone();
        let waker = service_waker.clone();
        let options = stream::Options {
            binding: stream_binding.clone(),
            broker: broker.clone(),
            gate: if private { private_gate.clone() } else { public_gate.clone() },
            timeout_ms: config.timeout_ms,
            maximum_bytes: config.maximum_record_bytes,
            duration,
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
            declared: if private {
                declared_private.clone()
            } else {
                declared_public.clone()
            },
            stop: stop.clone(),
            tuning: config.stream_tuning(),
            inflight: Some(inflight[usize::from(private)].clone()),
            ping_now: private.then(|| private_ping.clone()),
        };
        let overload = options.overload.clone();
        workers.push(std::thread::spawn(move || {
            let result = options.binding.venue.execution_adapter().run_stream(options, &mut |r| {
                // A queued record holds the frame as the worker decoded it
                // (`stream::Body`); the service never reads its bytes.
                let connection = r.connection;
                let disconnect = matches!(r.body, stream::Body::Ended { .. });
                let side = usize::from(private);
                let cost = r.retained_bytes();
                let sent = if bytes.admit(side, cost) {
                    tx.send(Ok(r)).map_err(|_| {
                        bytes.release(side, cost);
                        mpsc::TrySendError::Disconnected(())
                    })
                } else {
                    Err(mpsc::TrySendError::Full(()))
                };
                match sent {
                    Ok(()) => {
                        waker.unpark();
                        Ok(())
                    }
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
            // Also when the worker ends without one: the service sees the
            // closed queue at once.
            waker.unpark();
        }));
    }
    drop(tx_public);
    drop(tx_private);
    let mut records = 0u64;
    let mut maximum_ingress_lag_ns = 0u64;
    let mut last_ingress_lag_ns = None;
    let mut failures = 0u64;
    let mut shutdown_deadline = None;
    let mut clean_shutdown = false;
    let mut shutdown_started_ns = None;
    // Latest public connection whose backlog is dropped across a clock jump.
    let mut shed_public: Option<u32> = None;
    let mut dropped = 0u64;
    // Latest public connection that overloaded, and the overload whose gap
    // is not declared yet: (connection, journaled). `journaled` counts that
    // connection's public records applied and journaled after the service
    // saw the overload, not those it had already applied before. The gap is
    // declared where that connection's queued records end: at its end
    // record or once nothing public is queued. The worker reconnects only
    // after that (`declared_public`), so no successor's record and no later
    // overload precedes the declaration.
    let mut overloaded_public: Option<u32> = None;
    let mut overload_open: Option<(u32, u64)> = None;
    // Declare the gap of the open overload: what follows its last queued
    // record was not observed. The worker may then resubscribe.
    macro_rules! declare_overload_gap {
        () => {
            if let Some((connection, journaled)) = overload_open.take() {
                declared_public.request(connection);
                session.disconnect_public(&mut engine, PUBLIC_OVERLOAD_HALT)?;
                if let Some(driver) = &mut driver {
                    driver.reset_recovery(&mut engine)?;
                }
                report_input_fault(&runlog, engine.state(), false, format!(
                    "public ingress overload: connection {connection} not observed after its last queued record ({})",
                    ingress_bytes.describe(),
                ));
                runlog.emit(
                    Log::new(Category::Connection, Reason::ReconnectIngressOverload)
                        .stream(false)
                        .epoch(connection.into())
                        .wal_seq(engine.wal_sequence())
                        .value("backlog_journaled", journaled)
                        .detail(PUBLIC_OVERLOAD_HALT),
                );
                failures += 1;
            }
        };
    }
    // Set once the core WAL reached its safety reserve (PUBLIC_WAL_RESERVE).
    let mut public_stopped = false;
    let mut clock = ClockWatch::new(ClockJumpConfig::default());
    // Anchor the first turn to the same wall sample as the reactor epoch.
    clock.turn(0, startup_wall_ns);
    // Journal replay and learning recovery ran since that sample. They are
    // not a stalled loop: only the two clocks diverging during them counts.
    clock.settle(
        u64::try_from(origin.elapsed().as_nanos()).map_err(|_| "service clock overflow")?,
        wall(),
    );
    let mut clock_jumps = 0u64;
    // Latest connections a record came from.
    let mut public_connection: Option<u32> = None;
    let mut private_connection: Option<u32> = None;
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
        runlog.emit(event.wal_seq(engine.wal_sequence()));
        if !matches!(outcome, StopExitOutcome::Settled { .. }) {
            eprintln!("emergency exit before stop incomplete: {outcome:?}; venue deadman remains");
        }
    };
    let mut last_status: Option<Instant> = None;
    crate::model_lifecycle::placement::enter_event_thread();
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
                report_input_fault(&runlog, engine.state(), true, notice);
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
                // A flat stop needs one recovery cycle to sweep and
                // reconcile. With inventory the stop reduces it to zero
                // (reduce-only) and exits only once everything is
                // reconciled; the unit's stop timeout ends a stop that cannot
                // settle, and the watchdog keeps protecting what is left.
                let wait = if startup_interrupted {
                    eprintln!("stop requested during startup; no connection was opened");
                    Duration::ZERO
                } else if engine.state().ledger.position == 0 {
                    Duration::from_millis(execution.recovery.maximum_cycle_ms)
                } else {
                    Duration::from_secs(24 * 60 * 60)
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
                let authority_minimum_request_ns =
                    base_ns.checked_add(mono).ok_or("clock reset overflow")?;
                public_gate.store(false, Ordering::Relaxed);
                private_gate.store(false, Ordering::Relaxed);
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
                // Everything queued was read before the jump was seen: the
                // public backlog is dropped (as shed records, not as an
                // overload), the book resubscribed from a snapshot.
                if let Some(connection) = public_connection {
                    shed_public = Some(shed_public.map_or(connection, |s| s.max(connection)));
                    restart_public.request(connection);
                }
                // An overload whose gap is not declared yet is covered by
                // this break: its remaining backlog is shed with the rest.
                if let Some((connection, journaled)) = overload_open.take() {
                    declared_public.request(connection);
                    runlog.emit(
                        Log::new(Category::Connection, Reason::ReconnectIngressOverload)
                            .stream(false)
                            .epoch(connection.into())
                            .wal_seq(engine.wal_sequence())
                            .value("backlog_journaled", journaled)
                            .detail(CLOCK_JUMP),
                    );
                }
                session.disconnect_public(&mut engine, CLOCK_JUMP)?;
                engine.apply(Event::ClockDiscontinuity {
                    mono_gap_ns: jump.mono_gap_ns,
                    wall_gap_ns: jump.wall_gap_ns,
                })?;
                // Private evidence is never shed; the connection is replaced
                // and the account reconciled before anything is sent again.
                session.disconnect(&mut engine, true)?;
                if let Some(connection) = private_connection {
                    restart_private.request(connection);
                }
                if let Some(driver) = &mut driver {
                    driver.reset_clock_epoch(&mut engine)?;
                }
                engine.commit_pending()?;
            }
            // Bounded by the drain time like ingress, not by a record count.
            let serving = Instant::now();
            while serving.elapsed() < MAXIMUM_DRAIN {
                if driver.as_ref().is_some_and(|d| d.mutation_inflight()) {
                    break;
                }
                let Ok(message) = completed_rx.try_recv().or_else(|_| budget_rx.try_recv()) else {
                    break;
                };
                if let Some(driver) = &mut driver {
                    match message {
                        crate::broker::Message::Authorize { kind, reply } => {
                            let result = driver.admit_stream(&mut engine, kind);
                            if let Err(sent) = reply.send(result)
                                && let Ok(ticket) = sent.0
                            {
                                driver.finish_stream(&mut engine, ticket.id, None, None, None, Default::default())?;
                            }
                        }
                        crate::broker::Message::Complete {
                            id,
                            evidence,
                            status,
                            retry_after, counters,
                        } => {
                            driver.finish_stream(&mut engine, id, evidence, status, retry_after, counters)?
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
                    request_waits: driver.as_ref().map(|driver| driver.request_waits(engine.state(), broker.message_wait_ms())
                        .unwrap_or_else(|reason| vec![serde_json::json!({"reason": reason})])).unwrap_or_default(),
                    ingress_records: records,
                    retained_wal_bytes: engine.retained_wal_bytes(),
                    shed_records: dropped,
                    runlog_dropped_records: runlog.dropped(),
                    runlog_truncated_diagnostics: runlog.truncated_diagnostics(),
                    runlog_persistence_errors: runlog.persistence_errors(),
                    last_ingress_lag_ns,
                    maximum_ingress_lag_ns,
                    decisions: session.decision_counts().0,
                    decisions_chosen: session.decision_counts().1,
                    decisions_unknown: session.decision_counts().2,
                    decision_refusals: session.decision_counts().3,
                    economic_candidates: session.economic_candidates(),
                    public_redeliveries: session.public_redeliveries(),
                    trading_sends: driver.as_ref().map_or_else(
                        crate::rest::TradingSendCounts::default,
                        crate::driver::Driver::trading_send_counts,
                    ),
                    command_connection_unavailable: driver.as_ref()
                        .and_then(|driver| driver.command_unavailable().map(str::to_owned)),
                    operating: match &operating_status {
                        Some((at, status)) if at.elapsed() < crate::status_server::FILE_INTERVAL => status.clone(),
                        _ => {
                            let status = Arc::new(operating.status(engine.state(), &latency, &runlog));
                            operating_status = Some((Instant::now(), status.clone()));
                            status
                        }
                    },
                };
                crate::status_server::publish(&status_shared, now, runtime, || {
                    mm_core::status::snapshot(&engine.state(), now)
                });
                last_status = Some(Instant::now());
            }
            // Drain a bounded batch of ingress records per turn. The batch is
            // bounded by MAXIMUM_DRAIN so a continuously full queue cannot starve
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
            loop {
                // Not while one is still being written: the next begins when
                // that one has finished, and ingress is not held for it.
                if checkpoint_job.is_none() && engine.checkpoint_due() {
                    // A routine checkpoint yields to the foreground like other
                    // background work, but never past the point where the WAL
                    // it alone reclaims could reach the Risk budget: one more
                    // checkpoint interval of growth (`every_bytes`, the most
                    // the WAL grows before the next chance) would latch the
                    // WAL budget halt. From there it is taken at once, like
                    // the operating-close checkpoint, whatever the host's CPU
                    // or the background slot (`wal_reserve_at_stake` is part
                    // of `checkpoint_requires_priority`).
                    if engine.checkpoint_requires_priority() {
                        checkpoint_cut = true;
                        break;
                    }
                    if !checkpoint_contended {
                        match crate::model_lifecycle::background::try_slot(
                            crate::model_lifecycle::background::Kind::Checkpoint, None,
                        ) {
                            Some(slot) => {
                                checkpoint_slot = Some(slot);
                                checkpoint_cut = true;
                                break;
                            }
                            None => checkpoint_contended = true,
                        }
                    }
                }
                if drained > 0 {
                    let elapsed = draining.elapsed();
                    // Use this turn's mean cost only to yield early.
                    // It is not a guarantee about the next record.
                    let observed_per_record = elapsed / drained as u32;
                    if elapsed >= MAXIMUM_DRAIN
                        || observed_per_record >= MAXIMUM_DRAIN.saturating_sub(elapsed)
                    {
                        drain_cut = true;
                        break;
                    }
                }
                // Overloads first: they decide what the next record is worth.
                if overload_private.latest().is_some() {
                    engine.commit_pending()?;
                    runlog.emit(
                        Log::new(Category::Connection, Reason::PrivateIngressOverload).stream(true),
                    );
                    session.disconnect(&mut engine, true)?;
                    report_input_fault(&runlog, engine.state(), true,
                        format!("private ingress overload: evidence lost ({})", ingress_bytes.describe()));
                    failures += 1;
                    engine.commit_pending()?;
                    stop_exit(&mut engine, &mut session, &mut driver, &mut injected_exit);
                    return Err(
                        "private evidence queue overloaded; private evidence cannot be shed, \
                         service stopped and recovery-locked"
                            .into(),
                    );
                }
                // A public overload: the worker queued everything it read
                // before the record it could not queue, and raised this flag
                // after (`stream::Restart` orders the two). Its queued
                // records are applied below; the gap follows the last one.
                if let Some(connection) = overload_public.latest()
                    && overloaded_public.is_none_or(|seen| connection > seen)
                {
                    overloaded_public = Some(connection);
                    overload_open = Some((connection, 0));
                }
                // Nothing public left queued: the overloaded connection's
                // records all came before.
                if overload_open.is_some() && !ingress.public_queued() {
                    declare_overload_gap!();
                }
                let Ok(received) = ingress.next() else {
                    break;
                };
                drained = drained.checked_add(1).ok_or("drain count overflow")?;
                if let Ok(record) = &received {
                    let latest = if record.body.private() {
                        &mut private_connection
                    } else {
                        &mut public_connection
                    };
                    *latest = Some(latest.map_or(record.connection, |c| c.max(record.connection)));
                }
                // A public record read before a clock jump was seen carries a
                // receive stamp that is not its arrival time: it is not an
                // observation on this clock and is not journaled. Private
                // records are kept.
                if let Ok(record) = &received
                    && !record.body.private()
                    && shed_public.is_some_and(|shed| record.connection <= shed)
                {
                    dropped = dropped.saturating_add(1);
                    continue;
                }
                // The end of an overloaded connection is its gap, declared
                // once: it is not applied as a disconnect of its own, and
                // after the gap was declared it adds nothing. The end of an
                // earlier connection is its own disconnect.
                if let Ok(record) = &received
                    && matches!(record.body, stream::Body::Ended { private: false, .. })
                    && overloaded_public == Some(record.connection)
                {
                    declare_overload_gap!();
                    continue;
                }
                // A public record of the overloaded connection is one of its
                // queued facts.
                if let Ok(record) = &received
                    && !record.body.private()
                    && let Some((connection, journaled)) = &mut overload_open
                    && record.connection == *connection
                {
                    *journaled = journaled.saturating_add(1);
                }
                // A core WAL at its safety reserve can no longer record public
                // observations: stop them for this run, before one is refused.
                // Resubscribing cannot help, and journaling unusable records
                // would spend the evidence budget private records need.
                if let Ok(record) = &received
                    && !record.body.private()
                    && (public_stopped || engine.routine_headroom_exhausted())
                {
                    if !public_stopped {
                        public_stopped = true;
                        engine.commit_pending()?;
                        session.disconnect_public(&mut engine, PUBLIC_WAL_RESERVE)?;
                        report_input_fault(&runlog, engine.state(), false, format!(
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
                        crate::stage_marks::begin_if_idle(ingress_lag);
                        if let stream::Body::Ended { .. } = &record.body {
                            // The worker's reason is in the run log
                            // (`Connections::record` above).
                            if let Some(driver) = &mut driver {
                                driver.reset_recovery(&mut engine)?;
                            }
                        }
                        let private = record.body.private();
                        let private_frame = matches!(record.body, stream::Body::Private(_));
                        let public_alive = matches!(
                            record.body,
                            stream::Body::Public(_) | stream::Body::Heartbeat { private: false, .. }
                        );
                        let filter_units_before = engine.state().queue_filter_units_total();
                        let applying = Instant::now();
                        // A venue frame arrives decoded by its stream worker
                        // and is handed to the Core as it is.
                        let applied = match record.body {
                            stream::Body::PrivateReady => session
                                .transport_at(&mut engine, true, false, record.receive_ns, now)
                                .map(|_| ()),
                            stream::Body::Heartbeat { private, depth } => session
                                .transport_at(&mut engine, private, depth, record.receive_ns, now)
                                .map(|_| ()),
                            stream::Body::Ended { private, .. } => {
                                session.disconnect(&mut engine, private)
                            }
                            stream::Body::Public(frame) => session
                                .public_decoded_at(
                                    &mut engine,
                                    *frame,
                                    record.receive_ns,
                                    now,
                                    Some(record.connection),
                                    record.wall_time_ns,
                                    record.sampled_receive_ns,
                                )
                                .map(|_| ()),
                            stream::Body::Private(evidence) => {
                                if let Some([lower, upper]) = (*evidence).as_ref().ok().and_then(|evidence| evidence.event_ms).and_then(|event_ms| {
                                    private_report_delay_ns(engine.state(), event_ms, record.receive_ns)
                                }) {
                                    latency.record(Stage::PrivateEventToReceiveLower, lower);
                                    latency.record(Stage::PrivateEventToReceiveUpper, upper);
                                }
                                session
                                    .private_decoded_at(
                                        &mut engine,
                                        *evidence,
                                        record.receive_ns,
                                        now,
                                        record.wall_time_ns,
                                        Some(record.connection),
                                    )
                                    .map(|_| ())
                            }
                        };
                        let apply_ns = u64::try_from(applying.elapsed().as_nanos()).unwrap_or(u64::MAX);
                        latency.record(Stage::SessionApply, apply_ns);
                        // The same application less its queue filter
                        // expansion (the Core's cumulative count of
                        // entries formed, before and after), once the
                        // Learner has measured the filter's rate.
                        let units = engine.state().queue_filter_units_total().saturating_sub(filter_units_before);
                        if let Some(besides) = crate::model_lifecycle::resource_pressure::apply_besides_queue_filter_ns(apply_ns, units) {
                            latency.record(Stage::ApplyBesidesQueueFilter, besides);
                        }
                        emit_decision_notes(&runlog, &mut session, engine.state(), &mut operating, &mut latency);
                        if public_alive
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
                        // No commit here: the turn's flush hands the batch to
                        // the journal's durability worker at its end, and
                        // every risk-adding send's durable attempt covers all
                        // before it, the canonical fact prefix included.
                        if let Err(reason) = applied {
                            runlog.emit(
                                Log::new(Category::Connection, Reason::ApplyFailed)
                                    .stream(private)
                                    .epoch(record.connection.into())
                                    .detail(&reason),
                            );
                            if private_frame {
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
                            report_input_fault(&runlog, engine.state(), private, reason);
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
                        report_input_fault(&runlog, engine.state(), private, reason);
                        failures += 1;
                        return Err(
                            "stream worker exhausted; service remains recovery-locked".into()
                        );
                    }
                }
            }
            // The batch is applied. Its records are staged in the journal:
            // facts are already with the durability worker, observations
            // leave with this turn's flush. No send that can add risk
            // precedes its own durable attempt, which covers them.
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
            // Background work yields while a record is still queued at the
            // end of this turn. A drain that ended on its own bound (drain
            // time or a checkpoint cut) did not see the queues empty: their
            // heads, if any, are taken off now, the earlier received is
            // applied first by the next turn, and its age is the backlog's. Reported
            // on every turn, before anything below can end the turn early.
            if checkpoint_cut || drain_cut {
                let _ = ingress.queued();
            }
            crate::model_lifecycle::background::event_turn(ingress.held_receive_ns().map(|queued| {
                let now = base_ns.saturating_add(u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX));
                now.saturating_sub(queued)
            }));
            // Only what takes or replaces the journal's files waits for a
            // turn without a flush in flight: beginning a checkpoint (its
            // commit would otherwise wait on this thread for that flush and
            // then for its own) and completing one (segment reclamation).
            // The model tick, the decision and the control install do not:
            // their records are staged in memory and written by the
            // durability worker, and with an fsync of 70–150 ms a flush is
            // in flight on most turns. The turn's own flush starts at its
            // end, after this.
            let journal_flushing = engine.journal_flush_in_progress()?;
            if !journal_flushing && checkpoint_cut {
                let started = Instant::now();
                // Retiring a WAL segment must not erase unexported evidence.
                // The writer makes the journal durable and takes the state;
                // encoding, the read-back check and the synced write run on
                // their own thread.
                let begun = engine.checkpoint_begin();
                let spawned = begun.and_then(|work| {
                    // The learning statistics at the same cut, written after
                    // the Core checkpoint they resume from.
                    let learning = lifecycle.as_ref().and_then(|lifecycle| lifecycle.learning_checkpoint(work.cut()));
                    let (sender, receiver) = std::sync::mpsc::channel();
                    std::thread::Builder::new()
                        .name("core-checkpoint".into())
                        .spawn(move || {
                            // Linux nice is per-thread; other Unix targets may
                            // lower the whole Trader process with setpriority.
                            #[cfg(target_os = "linux")]
                            crate::model_lifecycle::lower_priority();
                            let _unit = crate::model_lifecycle::background::Unit::begin(
                                crate::model_lifecycle::background::Kind::Checkpoint,
                            );
                            // The Core checkpoint is reported as soon as it
                            // is written: finishing it, reclaiming the WAL
                            // and the next checkpoint do not wait for the
                            // observation thread to reach this cut. The
                            // statistics follow when it has; their outcome
                            // is in the learning status.
                            let written = work.write();
                            let core_written = written.is_ok();
                            let _ = sender.send(written);
                            if core_written && let Some(learning) = learning {
                                learning.write();
                            }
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
            let written = if journal_flushing {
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
                let finished = match result {
                    Ok(file) => {
                        // Learning keeps the segments its observation
                        // thread has yet to read and those after its last
                        // written statistics checkpoint, while one more
                        // checkpoint interval still fits under the Risk
                        // budget: statistics that lose their records after
                        // that are formed again at the head.
                        // Reclaimed segments and other writers on the disk
                        // move the budget: refit it to the space now free.
                        let learning_through = if engine.wal_reserve_at_stake() {
                            u64::MAX
                        } else {
                            lifecycle.as_ref().map_or(u64::MAX, |lifecycle| lifecycle.learning_reclaim_through())
                        };
                        engine.checkpoint_finish_through(file, learning_through).and_then(|report| {
                            engine.fit_journal_to_disk(config.maximum_core_wal_bytes)?;
                            Ok(report)
                        })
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
                        if let Some(limit) = report.reclaim_through {
                            checkpoint = checkpoint.value("reclaim_through", limit);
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
                operating.end_turn();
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
            }
            let no_backlog = !checkpoint_cut && !drain_cut;
            // The drain ended at its time bound, not at an empty
            // queue (a checkpoint ending it early says nothing of the queue).
            let ingress_backlog = drain_cut;
            let emit_lifecycle_notes = |notes: Vec<crate::model_lifecycle::Note>, engine: &Engine| {
                        for note in notes {
                            let mut event = Log::new(Category::Model, Reason::ModelLifecycle)
                                .wal_seq(engine.wal_sequence())
                                .value("epoch", engine.state().model_epoch)
                                .detail(&format!("{:?}: {}", note.phase, note.detail));
                            if let Some(hash) = &note.model_sha256 {
                                event = event.hash(hash);
                            }
                            for (name, value) in note.values {
                                event = event.value(name, value);
                            }
                            runlog.emit(event);
                        }
            };
            let serving = shutdown_deadline.is_none()
                && !execution.emergency_only;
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
                if !ingress.queued() && ceiling >= engine.state().clock_ns {
                    quiet = Some(ceiling);
                }
            }
            // Install the learning host's release before this turn's timer
            // can add derived health or no-message evidence.
            // Protection and account gating remain on the writer.
            if serving && let Some(lifecycle) = &mut lifecycle {
                let at = quiet.unwrap_or(engine.state().clock_ns);
                let lifecycle_started = std::time::Instant::now();
                let notes = lifecycle.tick(&mut engine, &mut session, at)?;
                // Every tick's duration goes to the operating window's
                // distribution (no stderr, no fixed reporting threshold).
                latency.record_since(Stage::LifecycleTick, lifecycle_started);
                emit_lifecycle_notes(notes, &engine);
                lifecycle.publish_status();
            }
            if let Some(ceiling) = quiet {
                let reviewed = session.tick_model(&mut engine, ceiling);
                emit_decision_notes(&runlog, &mut session, engine.state(), &mut operating, &mut latency);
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
            // Safety, leases, deadman, recovery and timeouts are served every
            // loop iteration under bounded ingress; they do not wait for a quiet
            // market or an empty ingress queue.
            let ticking = Instant::now();
            if driver.is_some() {
                if let Some(previous) = last_driver_tick.replace(ticking) {
                    latency.record(
                        Stage::DriverGap,
                        u64::try_from(ticking.duration_since(previous).as_nanos()).unwrap_or(u64::MAX),
                    );
                }
            }
            let tick = driver
                .as_mut()
                .map(|d| d.tick_with_ingress(&mut engine, &mut session, no_backlog))
                .and_then(|tick| match tick {
                    // Refused by the request budget before anything was
                    // recorded or sent: the next turn tries again. Stopping
                    // here took the Live service down on a busy second.
                    Err(reason) if crate::driver::budget_refused(&reason) => {
                        runlog.emit(Log::new(Category::Gate, Reason::DriverStepDeferred).detail(&reason));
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
            // A venue response was applied (ACK, rejection, cancel result):
            // the next command of the plan and the decision the changed
            // orders call for start in the next turn, which follows at once
            // instead of after the idle park (K7 refill).
            if matches!(&tick, Some(Ok(crate::session::Step::Sent(_)))) {
                service_waker.wake();
            }
            if let Some(driver) = &mut driver {
                for margin in driver.take_lease_margins() {
                    latency.record(Stage::LeaseMargin, margin);
                }
            }
            if let Some(trace) = driver.as_mut().and_then(crate::driver::Driver::take_send_trace) {
                operating.note_send(&trace, engine.state(), &mut latency);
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
                report_input_fault(&runlog, engine.state(), true, reason.clone());
                failures += 1;
                return Err(format!("scheduler driver failed: {reason}; service stopped").into());
            }
            if let Some(driver) = &mut driver {
                driver.release_cancel(&mut engine, &session)?;
            }
            if let Some(driver) = &driver {
                public_gate.store(driver.stream_ready(engine.state(), false), Ordering::Relaxed);
                private_gate.store(driver.stream_ready(engine.state(), true), Ordering::Relaxed);
            }
            watch.observe(&runlog, engine.state(), now);
            if let Some(driver) = &mut driver
                && driver.unsent_dispatch()
            {
                // The last check of an order write still held back (K8):
                // its attempt durable, then the hard facts as this turn
                // left them. A write that passes leaves when the turn ends;
                // the records staged after its attempt (public evidence,
                // health, later decisions) follow on the durability worker
                // and are not waited for, the attempt and everything
                // before it being durable.
                driver.revalidate_pending(&mut engine, &session)?;
            }
            // The turn's one flush: what it staged and nobody waits for
            // (public evidence, health, read-only service records, a
            // decision, a control install) goes to the durability worker,
            // one range at a time. Synced inline it blocked this thread
            // about 60 times a second on Tokyo (IO pressure ~11%). Anything
            // a send or a checkpoint needs is made durable on its own.
            engine.flush_pending_async()?;
            latency.record_fsyncs(engine.journal_fsyncs());
            for ns in engine.take_journal_fsync_ns() {
                latency.record(Stage::WalCommit, ns);
            }
            // Quote coverage and gap attribution (#408): the time since the
            // last turn goes to the state that held over it.
            let observed_ns =
                base_ns.saturating_add(u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX));
            operating.observe(
                engine.state(),
                observed_ns,
                session.decision_due_since().is_some(),
                Some((ingress_backlog, dropped)),
                &mut latency,
            );
            if latency.due() {
                let window = operating.close_window(engine.state(), &runlog);
                latency.flush(&runlog, Some(window));
            }
            if let Some(driver) = &mut driver {
                driver.finish_mutation_turn();
            }
            if drained == 0 && ingress.poll().is_err() {
                // A bounded park avoids an idle spin while preserving
                // deadline turns. A stream record, a finished decision, a
                // durable attempt or a venue response ends it at once
                // (`wake::Waker`). At 100 us the idle loop ran ~10^4
                // turns/s, each rebuilding the status snapshot and statting
                // the stop file: 0.31 vCPU with no model on the Tokyo host
                // (perf, 2026-11-26), more than its sustained CPU baseline.
                // Every deadline the loop serves (health and lease TTLs in
                // seconds) is far coarser than IDLE_PARK.
                let mut disconnected = false;
                service_waker.park(IDLE_PARK, || match ingress.poll() {
                    Ok(()) => true,
                    Err(mpsc::TryRecvError::Empty) => false,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        true
                    }
                });
                if disconnected {
                    break;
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
    if let Some((connection, journaled)) = overload_open.take() {
        declared_public.request(connection);
        // Stopping: what the connection did not deliver is not observed by
        // this run either; the next run's subscription starts afresh.
        runlog.emit(
            Log::new(Category::Connection, Reason::ReconnectIngressOverload)
                .stream(false)
                .epoch(connection.into())
                .wal_seq(engine.wal_sequence())
                .value("backlog_journaled", journaled)
                .detail("service stopping"),
        );
    }
    stop.store(true, Ordering::Relaxed);
    status_stop.store(true, Ordering::Relaxed);
    drop(budget_rx);
    drop(ingress);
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
        engine.apply(Event::Trip {
            reason: "private_connection_lost".into(),
        })?;
        watch.observe(&runlog, engine.state(), engine.state().clock_ns);
        // Final order state transitions and stop-exit records are evidence too.
        eprintln!("shutdown: committing final evidence, elapsed_ms={}",
            shutdown_teardown_started.elapsed().as_millis());
        let committed = engine.commit_pending();
        result?;
        committed?;
        engine.apply(Event::ServiceStopped { clean: clean_shutdown })?;
        Ok(Report {
            environment: config.binding.environment,
            deployment: config.binding.deployment.clone(),
            repaired_tails,
            clean_shutdown,
            decisions: session.decision_counts().0,
            decisions_chosen: session.decision_counts().1,
            decisions_unknown: session.decision_counts().2,
            decision_refusals: session.decision_counts().3,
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
    operating.observe(
        engine.state(),
        base_ns.saturating_add(u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)),
        false,
        None,
        &mut latency,
    );
    let window = operating.close_window(engine.state(), &runlog);
    latency.flush(&runlog, Some(window));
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
    report_incident_failure(engine.state().sequence);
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
/// after full account reconciliation.
fn resume_after_stop(
    config: &ConfigFile,
    last_stop: Option<mm_core::engine::ServiceStop>,
    engine: &mut Engine,
    session: &mut Session,
    runlog: &crate::runlog::RunLog,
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
            let mut event = Log::new(Category::Process, Reason::ResumeAfterCleanStop)
                .wal_seq(sequence)
                .value("stop_sequence", stop_sequence);
            if latched {
                session.set_clear_shutdown_on_reconcile(true);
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
            let reason = if latched {
                session.set_clear_shutdown_on_reconcile(true);
                format!("{reason}; {SHUTDOWN_HALT} cleared by the first complete reconciliation")
            } else {
                reason
            };
            runlog.emit(
                Log::new(Category::Process, Reason::ResumeAfterUncleanStop)
                    .wal_seq(sequence)
                    .detail(&reason),
            );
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
}
/// Whether the book left by a committed `public` record needs a fresh
/// subscription: it is invalid, or not usable even at the instant the record
/// was read from the socket.
///
/// Judged at the record's receive time, not at apply time. A record applied
/// late is a processing backlog: the connection carried it in time and a new
/// subscription cannot make the service faster. The book is still stale at
/// apply time, so the gate admits no risk on it. The backlog is bounded by the
/// public ingress queue alone: when it is full the connection overloads and
/// its gap is declared after its queued records. Private facts have their
/// own bounded queue, which a full public queue never blocks; both are taken
/// in receive order.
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
    Ok(CooldownCleared {
        cleared: true,
        blocked_until_ms,
        wal_seq,
        note: note.to_owned(),
        guide: CLEAR_COOLDOWN_GUIDE,
    })
}
/// Operator instructions for `clear_operator_halt`, printed with its result.
pub const CLEAR_OPERATOR_HALT_GUIDE: &str = "Releases external_algo_order, margin_call or \
account_restricted after the operator checked the account at the venue: for \
external_algo_order that no conditional, algo, strategy or grid order of the account remains \
and whoever placed them is stopped; for margin_call that the margin ratio is back where the \
mandate allows, and for account_restricted that the venue lifted the restriction reported \
by the write response. Stop the service first (this command needs the core WAL's writer lock). Pass \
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
    let mut config = parse_config(&bytes)?;
    config.approved_config_sha256 = Some(approved_sha256.to_owned());
    Ok(config)
}

fn parse_config(bytes: &[u8]) -> Result<ConfigFile> {
    let mut config: ConfigFile = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    derive_network_timing(&mut config)?;
    derive_recovery_cadence(&mut config)?;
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
        && swept
        && state.recovery.as_ref()
            .is_some_and(|r| r.issues.is_empty() && r.completed_ns >= started_ns)
}
