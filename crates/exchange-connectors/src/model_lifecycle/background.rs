//! Self-limiting of the Trader's background work (final design K0 fast and
//! slow paths, K5 minimal background valuation, K7 performance contract,
//! §16.3; #409 M0).
//!
//! Background work is everything the Trader can rebuild later: public
//! parameter fits, control and inventory reference solves, routine
//! checkpoints, operator status. It yields to authoritative facts and to
//! decisions according to what the host delivers, and every refusal names
//! the resource that was short:
//!
//! - `foreground_backlog`: the event thread ended its last turn with ingress
//!   records still queued (its own drain bound, `daemon::MAXIMUM_DRAIN` and
//!   `MAXIMUM_BATCH_RECORDS`, stopped the drain, not an empty queue), or the
//!   foreground threads use every core the host delivers.
//! - `steal`: the hypervisor withheld CPU (`/proc/stat` steal: exhausted
//!   burst credits on a burstable host) or the cgroup quota throttled the
//!   Trader, and the unit would have fitted without that.
//! - `memory`: a measured memory stall, an enforced cgroup boundary, or no
//!   headroom left for solver buffers.
//! - `deadline`: the unit's measured CPU need does not fit inside the
//!   validity of its result even on a whole core.
//! - `unobserved`: the host observation is stale, so nothing is known.
//!
//! No rule here has a tuned constant. The rate a background thread can
//! obtain is `min(1 - steal, cpus * (1 - steal) - foreground CPU rate)`, all
//! three measured over the last observation interval. A unit's CPU need is
//! the thread CPU time its last completed run took. The validity is the one
//! its result is published with.
//!
//! A decision or the event thread never waits for a core the learning
//! thread holds: that thread runs in the kernel's idle scheduling class, so
//! any runnable foreground thread preempts it. The rules above cover what
//! the scheduler cannot see: CPU the host no longer supplies, results that
//! would arrive after their validity, and memory.
use serde::{Deserialize, Serialize};
use std::{
    cell::Cell,
    sync::{
        LazyLock, Mutex, MutexGuard, OnceLock, TryLockError,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use super::resource_pressure;

/// The resource a deferred or stopped background unit was short of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shortage {
    ForegroundBacklog,
    Steal,
    Memory,
    Deadline,
    Unobserved,
}

const CAUSES: usize = 5;

impl Shortage {
    const ALL: [Self; CAUSES] =
        [Self::ForegroundBacklog, Self::Steal, Self::Memory, Self::Deadline, Self::Unobserved];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::ForegroundBacklog => "foreground_backlog",
            Self::Steal => "steal",
            Self::Memory => "memory",
            Self::Deadline => "deadline",
            Self::Unobserved => "unobserved",
        }
    }
}

/// One kind of background unit of work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    /// The public QR-Hawkes warm-up fit.
    PublicFit,
    /// The fitted trainer replays the observations deferred during its fit.
    PublicCatchUp,
    /// One pass of the control solver (model, continuation, reference).
    ControlSolve,
    /// The inventory reference with policy improvement (Howard iteration).
    FullReference,
    /// The published reference policy evaluated under the new law.
    FixedReference,
    /// The score range between a published reference and its replacement.
    ReplacementScore,
    /// Encoding and writing a routine Core and learning checkpoint.
    Checkpoint,
    /// Encoding and writing operator status files.
    Status,
}

const KINDS: usize = 8;

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::PublicFit => "public_fit",
            Self::PublicCatchUp => "public_catch_up",
            Self::ControlSolve => "control_solve",
            Self::FullReference => "full_reference",
            Self::FixedReference => "fixed_reference",
            Self::ReplacementScore => "replacement_score",
            Self::Checkpoint => "checkpoint",
            Self::Status => "status",
        }
    }
}

/// What a unit needs to be worth starting: the CPU time its last run took
/// and how long its result stays valid from now.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Need {
    pub cpu_ns: u64,
    pub validity_ns: u64,
}

type Counters<const N: usize> = [AtomicU64; N];

/// Deferral episodes by kind and cause. An episode starts when a kind is
/// refused for a cause other than the one it is already waiting on, and
/// ends when a unit of that kind is admitted.
static DEFERRED: [Counters<CAUSES>; KINDS] = [const { [const { AtomicU64::new(0) }; CAUSES] }; KINDS];
/// The cause (index + 1) each kind is waiting on now; 0 when it is not.
static WAITING_ON: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// Units that started and were then refused a resource, by cause.
static STOPPED: Counters<CAUSES> = [const { AtomicU64::new(0) }; CAUSES];
static UNITS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
static UNIT_WALL_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
static UNIT_CPU_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
static LAST_WALL_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// 0 until a unit of the kind has completed with a measured CPU time.
static LAST_CPU_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// Times the learning thread stood still inside a unit for the event
/// thread's backlog, and for how long.
static PAUSES: AtomicU64 = AtomicU64::new(0);
static PAUSED_NS: AtomicU64 = AtomicU64::new(0);
/// Age of the newest record the event thread took in a turn that left
/// records queued; 0 once a turn has emptied the queue.
static BACKLOG_AGE_NS: AtomicU64 = AtomicU64::new(0);
/// When the learning thread's current job began to wait (ms from `ORIGIN`,
/// plus one); 0 when none waits.
static JOB_WAITING_SINCE_MS: AtomicU64 = AtomicU64::new(0);
static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
/// The learning thread, to wake when the backlog it stands still for ends.
static LEARNER: OnceLock<std::thread::Thread> = OnceLock::new();
/// One rebuildable job at a time among the solver's reference work and
/// routine checkpoints. The event thread only ever tries it.
static SLOT: Mutex<()> = Mutex::new(());

thread_local! {
    static BACKGROUND_THREAD: Cell<bool> = const { Cell::new(false) };
}

fn elapsed_ms() -> u64 {
    u64::try_from(ORIGIN.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The event thread reports each turn of its loop: whether its drain ended
/// on its own bound with records still queued, and the ingress lag of the
/// last record it took.
pub(crate) fn event_turn(behind: bool, last_ingress_lag_ns: Option<u64>) {
    let age = if behind { last_ingress_lag_ns.unwrap_or(0).max(1) } else { 0 };
    let previous = BACKLOG_AGE_NS.swap(age, SeqCst);
    if previous != 0 && age == 0
        && let Some(learner) = LEARNER.get()
    {
        // No lock and no system call unless the learner is parked.
        learner.unpark();
    }
}

fn backlog_age_ns() -> Option<u64> {
    Some(BACKLOG_AGE_NS.load(SeqCst)).filter(|&age| age != 0)
}

/// The learning thread: every unit it runs is background work. It enters
/// the idle scheduling class, below every other thread of the Trader
/// (the decision worker and the writers run at nice 19 in the normal
/// class), and registers for the per-thread CPU reading.
pub(crate) fn enter_learning_thread() {
    BACKGROUND_THREAD.with(|flag| flag.set(true));
    let _ = LEARNER.set(std::thread::current());
    #[cfg(target_os = "linux")]
    {
        // SAFETY: both calls act on the calling thread with plain values.
        let idle = unsafe {
            let parameters: libc::sched_param = std::mem::zeroed();
            libc::sched_setscheduler(0, libc::SCHED_IDLE, &parameters) == 0
        };
        if !idle {
            super::lower_priority();
        }
    }
    resource_pressure::register_learning_thread();
}

/// Called where a running solver asks for a buffer. On the learning thread
/// it stands still while the event thread has a backlog; the unit's own
/// deadline is read again by the caller when this returns.
pub(crate) fn yield_to_foreground() {
    if !BACKGROUND_THREAD.with(Cell::get) || backlog_age_ns().is_none() {
        return;
    }
    let started = Instant::now();
    PAUSES.fetch_add(1, SeqCst);
    while backlog_age_ns().is_some() {
        // `event_turn` unparks after it clears the backlog; a token set
        // between this check and the park makes the park return at once.
        std::thread::park();
    }
    PAUSED_NS.fetch_add(u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX), SeqCst);
}

/// A running unit on the learning thread was refused a resource.
#[cfg(target_os = "linux")]
pub(crate) fn note_stopped(cause: Shortage) {
    if BACKGROUND_THREAD.with(Cell::get) {
        STOPPED[cause as usize].fetch_add(1, SeqCst);
    }
}

/// A unit ended on its publication deadline.
pub(crate) fn note_deadline_stop() {
    STOPPED[Shortage::Deadline as usize].fetch_add(1, SeqCst);
}

/// The rate (millionths of a core) one background thread can obtain now,
/// with the measurements it came from; `None` when the host is not measured.
fn background_rate() -> Option<(u64, resource_pressure::Cpu)> {
    let cpu = resource_pressure::cpu()?;
    let delivered = 1_000_000u64.saturating_sub(cpu.steal_ppm);
    let foreground = cpu.process_ppm.saturating_sub(cpu.learning_ppm);
    let spare = cpu.cpus.saturating_mul(delivered).saturating_sub(foreground);
    Some((spare.min(delivered), cpu))
}

/// Why a background unit may not start now, if it may not.
///
/// With a `need`, the unit must complete inside its validity at the rate
/// measured now. The cause is the first of these it would have fitted
/// without: the foreground's CPU use, then the host's steal; if it fits
/// neither way, its own need exceeds its validity.
pub(crate) fn shortage(need: Option<Need>) -> Option<Shortage> {
    if let Some(cause) = resource_pressure::host_shortage() {
        return Some(cause);
    }
    if backlog_age_ns().is_some() {
        return Some(Shortage::ForegroundBacklog);
    }
    let (rate, cpu) = background_rate()?;
    let delivered = 1_000_000u64.saturating_sub(cpu.steal_ppm);
    if rate == 0 {
        let foreground = cpu.process_ppm.saturating_sub(cpu.learning_ppm);
        return Some(if cpu.cpus.saturating_mul(1_000_000) > foreground {
            Shortage::Steal
        } else {
            Shortage::ForegroundBacklog
        });
    }
    let need = need?;
    // Wall time to deliver `cpu_ns` of CPU at `rate` millionths of a core.
    let completes_at = |rate: u64| {
        rate != 0 && u128::from(need.cpu_ns) * 1_000_000 < u128::from(need.validity_ns) * u128::from(rate)
    };
    if completes_at(rate) {
        None
    } else if completes_at(delivered) {
        Some(Shortage::ForegroundBacklog)
    } else if completes_at(1_000_000) {
        Some(Shortage::Steal)
    } else {
        Some(Shortage::Deadline)
    }
}

/// Record that a unit of `kind` was not started for `cause`. Returns whether
/// this began a new episode (the kind was not already waiting on it).
pub(crate) fn note_deferred(kind: Kind, cause: Shortage) -> bool {
    let code = cause as u64 + 1;
    if WAITING_ON[kind as usize].swap(code, SeqCst) == code {
        return false;
    }
    DEFERRED[kind as usize][cause as usize].fetch_add(1, SeqCst);
    true
}

pub(crate) fn note_admitted(kind: Kind) {
    WAITING_ON[kind as usize].store(0, SeqCst);
}

/// The CPU time the last completed unit of `kind` took on its thread.
pub(crate) fn last_cpu_ns(kind: Kind) -> Option<u64> {
    Some(LAST_CPU_NS[kind as usize].load(SeqCst)).filter(|&cpu| cpu != 0)
}

/// Units of `kind` completed so far.
pub(crate) fn units(kind: Kind) -> u64 {
    UNITS[kind as usize].load(SeqCst)
}

fn slot() -> Option<MutexGuard<'static, ()>> {
    match SLOT.try_lock() {
        Ok(slot) => Some(slot),
        Err(TryLockError::Poisoned(slot)) => Some(slot.into_inner()),
        Err(TryLockError::WouldBlock) => None,
    }
}

/// The slot for one rebuildable job, when nothing is short and no other job
/// holds it. Never waits: the event thread takes routine checkpoints here.
pub(crate) fn try_slot(kind: Kind, need: Option<Need>) -> Option<MutexGuard<'static, ()>> {
    if let Some(cause) = shortage(need) {
        note_deferred(kind, cause);
        return None;
    }
    let slot = slot()?;
    note_admitted(kind);
    Some(slot)
}

/// `try_slot` with the unit's wall and CPU time measured until it is dropped.
/// On the learning thread a backlog of the event thread is waited out
/// first, so a pass already under way does not lose its reference work to it.
pub(crate) fn try_unit(kind: Kind, need: Option<Need>) -> Option<(MutexGuard<'static, ()>, Unit)> {
    yield_to_foreground();
    let slot = try_slot(kind, need)?;
    Some((slot, Unit::begin(kind)))
}

/// The learning thread waits its turn for a job it must still run: a fit
/// that has an adoption state waiting, or the replay of observations
/// deferred for it. `yields_to_foreground` is false for the replay of real
/// observations, which waits only for memory and a current host reading.
pub(crate) fn wait_for_slot(kind: Kind, yields_to_foreground: bool) -> MutexGuard<'static, ()> {
    loop {
        let cause = if yields_to_foreground {
            shortage(None)
        } else {
            resource_pressure::host_shortage().filter(|cause| *cause != Shortage::Steal)
        };
        let Some(cause) = cause else { break };
        if note_deferred(kind, cause) {
            eprintln!("background {} deferred: {} ({})", kind.name(), cause.name(), describe());
        }
        let _ = JOB_WAITING_SINCE_MS.compare_exchange(0, elapsed_ms().saturating_add(1), SeqCst, SeqCst);
        // The inputs of the refusal change with the next host observation.
        std::thread::sleep(resource_pressure::OBSERVATION_INTERVAL);
    }
    note_admitted(kind);
    JOB_WAITING_SINCE_MS.store(0, SeqCst);
    SLOT.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// CPU time the calling thread has consumed.
fn thread_cpu_ns() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `time` is a valid out-pointer for the duration of the call.
        let time = unsafe {
            let mut time: libc::timespec = std::mem::zeroed();
            (libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) == 0).then_some(time)
        }?;
        u64::try_from(time.tv_sec).ok()?.checked_mul(1_000_000_000)?
            .checked_add(u64::try_from(time.tv_nsec).ok()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Wall and CPU time of one unit.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Measured {
    pub wall: Duration,
    pub cpu_ns: Option<u64>,
}

/// One background unit of work on the thread that runs it: its wall time
/// against the CPU time the thread received, recorded when it ends.
pub(crate) struct Unit {
    kind: Kind,
    started: Instant,
    cpu_started_ns: Option<u64>,
    recorded: bool,
}

impl Unit {
    pub(crate) fn begin(kind: Kind) -> Self {
        Self { kind, started: Instant::now(), cpu_started_ns: thread_cpu_ns(), recorded: false }
    }

    fn record(&mut self) -> Measured {
        self.recorded = true;
        let wall = self.started.elapsed();
        let cpu_ns = self.cpu_started_ns.zip(thread_cpu_ns()).map(|(from, to)| to.saturating_sub(from));
        let at = self.kind as usize;
        let wall_ns = u64::try_from(wall.as_nanos()).unwrap_or(u64::MAX);
        UNITS[at].fetch_add(1, SeqCst);
        UNIT_WALL_NS[at].fetch_add(wall_ns, SeqCst);
        LAST_WALL_NS[at].store(wall_ns, SeqCst);
        if let Some(cpu_ns) = cpu_ns {
            UNIT_CPU_NS[at].fetch_add(cpu_ns, SeqCst);
            // 0 means "not measured": a completed unit used at least 1 ns.
            LAST_CPU_NS[at].store(cpu_ns.max(1), SeqCst);
        }
        Measured { wall, cpu_ns }
    }

    pub(crate) fn end(mut self) -> Measured {
        self.record()
    }
}

impl Drop for Unit {
    fn drop(&mut self) {
        if !self.recorded {
            self.record();
        }
    }
}

/// Counts by the resource that was short.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Causes {
    pub foreground_backlog: u64,
    pub steal: u64,
    pub memory: u64,
    pub deadline: u64,
    pub unobserved: u64,
}

impl Causes {
    fn read(counters: &Counters<CAUSES>) -> Self {
        let count = |cause: Shortage| counters[cause as usize].load(SeqCst);
        Self {
            foreground_backlog: count(Shortage::ForegroundBacklog),
            steal: count(Shortage::Steal),
            memory: count(Shortage::Memory),
            deadline: count(Shortage::Deadline),
            unobserved: count(Shortage::Unobserved),
        }
    }
}

/// The units of one kind: wall time against the CPU time their thread
/// received, and the times a unit was not started, by cause.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct KindStatus {
    pub units: u64,
    pub wall_ns: u64,
    pub cpu_ns: u64,
    pub last_wall_ns: Option<u64>,
    pub last_cpu_ns: Option<u64>,
    /// Deferral episodes (see `note_deferred`).
    pub deferred: Causes,
    /// What a unit of this kind waits on now.
    pub waiting_on: Option<Shortage>,
}

impl KindStatus {
    fn read(kind: Kind) -> Self {
        let at = kind as usize;
        let units = UNITS[at].load(SeqCst);
        Self {
            units,
            wall_ns: UNIT_WALL_NS[at].load(SeqCst),
            cpu_ns: UNIT_CPU_NS[at].load(SeqCst),
            last_wall_ns: (units != 0).then(|| LAST_WALL_NS[at].load(SeqCst)),
            last_cpu_ns: last_cpu_ns(kind),
            deferred: Causes::read(&DEFERRED[at]),
            waiting_on: WAITING_ON[at].load(SeqCst).checked_sub(1)
                .and_then(|index| Shortage::ALL.get(usize::try_from(index).ok()?).copied()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Kinds {
    pub public_fit: KindStatus,
    pub public_catch_up: KindStatus,
    pub control_solve: KindStatus,
    pub full_reference: KindStatus,
    pub fixed_reference: KindStatus,
    pub replacement_score: KindStatus,
    pub checkpoint: KindStatus,
    pub status: KindStatus,
}

/// What the lifecycle reports about background work and the host capacity
/// it is admitted against (`model_lifecycle.json`, `learning.background`).
/// Plain values only: the event thread copies it without allocating.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct BackgroundStatus {
    /// From `/proc/stat` over the last observation interval. `None` off
    /// Linux, before two samples, or while the observation is stale.
    pub cpus: Option<u64>,
    pub steal_share: Option<f64>,
    /// Cores the host delivered: `cpus * (1 - steal_share)`.
    pub available_cpu_cores: Option<f64>,
    /// From `/proc/self/stat`: CPU rate of the whole Trader process.
    pub process_cpu_cores: Option<f64>,
    /// From `/proc/self/task/<tid>/stat`: CPU rate of the learning thread.
    pub background_cpu_cores: Option<f64>,
    /// The rate one background thread can obtain now.
    pub background_rate_cores: Option<f64>,
    /// CPU time the learning thread has consumed since it started.
    pub background_cpu_ns: Option<u64>,
    pub memory_headroom_bytes: Option<u64>,
    pub memory_pressured: bool,
    pub cgroup_cpu_throttled: bool,
    pub observation_stale: bool,
    /// Ingress lag of the last record of an event-thread turn that left
    /// records queued; `None` once a turn has emptied the queue.
    pub ingress_backlog_age_ns: Option<u64>,
    pub kinds: Kinds,
    /// Units that had started and were refused a resource, by cause.
    pub stopped: Causes,
    /// The learning thread standing still inside a unit for a backlog.
    pub foreground_pauses: u64,
    pub foreground_paused_ns: u64,
    /// The oldest background request not yet started: a control solve the
    /// host has due, or a fit or catch-up the learning thread holds.
    pub oldest_pending_request_age_ns: Option<u64>,
    /// Solve requests replaced by a newer cut before they started.
    pub solve_requests_merged: u64,
    /// The CPU need and validity the last control solve was admitted on.
    pub solve_need_cpu_ns: Option<u64>,
    pub solve_validity_ns: Option<u64>,
}

fn cores(ppm: u64) -> f64 {
    ppm as f64 / 1e6
}

/// The measurements a refusal was decided on, for a log line.
pub(crate) fn describe() -> String {
    let host = match background_rate() {
        Some((rate, cpu)) => format!(
            "{} cpus, steal {:.1}%, process {:.2} cores, learning thread {:.2} cores, background rate {:.2} cores",
            cpu.cpus, cores(cpu.steal_ppm) * 100.0, cores(cpu.process_ppm), cores(cpu.learning_ppm), cores(rate),
        ),
        None => "host CPU not measured".into(),
    };
    match backlog_age_ns() {
        Some(age) => format!("{host}, ingress backlog age {} ms", age / 1_000_000),
        None => host,
    }
}

/// Fill everything this module measures; the host adds its solve requests.
pub(crate) fn status() -> BackgroundStatus {
    let rate = background_rate();
    let cpu = rate.map(|(_, cpu)| cpu);
    let memory = resource_pressure::memory();
    BackgroundStatus {
        cpus: cpu.map(|cpu| cpu.cpus),
        steal_share: cpu.map(|cpu| cores(cpu.steal_ppm)),
        available_cpu_cores: cpu.map(|cpu| cores(cpu.cpus.saturating_mul(1_000_000u64.saturating_sub(cpu.steal_ppm)))),
        process_cpu_cores: cpu.map(|cpu| cores(cpu.process_ppm)),
        background_cpu_cores: cpu.map(|cpu| cores(cpu.learning_ppm)),
        background_rate_cores: rate.map(|(rate, _)| cores(rate)),
        background_cpu_ns: resource_pressure::learning_thread_cpu_ns(),
        memory_headroom_bytes: memory.headroom_bytes,
        memory_pressured: memory.pressured,
        cgroup_cpu_throttled: memory.cpu_throttled,
        observation_stale: memory.stale,
        ingress_backlog_age_ns: backlog_age_ns(),
        kinds: Kinds {
            public_fit: KindStatus::read(Kind::PublicFit),
            public_catch_up: KindStatus::read(Kind::PublicCatchUp),
            control_solve: KindStatus::read(Kind::ControlSolve),
            full_reference: KindStatus::read(Kind::FullReference),
            fixed_reference: KindStatus::read(Kind::FixedReference),
            replacement_score: KindStatus::read(Kind::ReplacementScore),
            checkpoint: KindStatus::read(Kind::Checkpoint),
            status: KindStatus::read(Kind::Status),
        },
        stopped: Causes::read(&STOPPED),
        foreground_pauses: PAUSES.load(SeqCst),
        foreground_paused_ns: PAUSED_NS.load(SeqCst),
        oldest_pending_request_age_ns: Some(JOB_WAITING_SINCE_MS.load(SeqCst)).filter(|&since| since != 0)
            .map(|since| elapsed_ms().saturating_sub(since - 1).saturating_mul(1_000_000)),
        solve_requests_merged: 0,
        solve_need_cpu_ns: None,
        solve_validity_ns: None,
    }
}
