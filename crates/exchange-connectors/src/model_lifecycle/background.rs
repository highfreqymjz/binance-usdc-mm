//! Self-limiting of the Trader's background work (final design K0 fast and
//! slow paths, K5 minimal background valuation, K7 performance contract,
//! §16.3; #409 M0).
//!
//! Background work is everything the Trader can rebuild later: public
//! parameter fits, control and inventory reference solves, routine
//! checkpoints, operator status. It yields to authoritative facts and to
//! decisions according to what the host delivers, and every refusal names
//! the one resource that was short (§16.3: CPU, steal, memory and backlog
//! are counted apart):
//!
//! - `ingress_backlog`: the event thread ended its last turn with a record
//!   still queued, or was behind for a share of the last observation
//!   interval that leaves the unit too little time.
//! - `observation_backlog`: the observation thread ended its last pass short
//!   of the records committed when it began.
//! - `foreground_cpu`: the Trader's other threads occupy the cores the host
//!   delivers.
//! - `steal`: the hypervisor withheld CPU (`/proc/stat` steal: exhausted
//!   burst credits on a burstable host).
//! - `cpu_quota`: the cgroup CPU quota throttled the Trader, or leaves the
//!   unit too little of it.
//! - `memory`: a measured memory stall, an enforced cgroup boundary, or no
//!   headroom left for solver buffers.
//! - `deadline`: the unit's CPU need does not fit inside its solve budget
//!   even on a whole core.
//! - `unobserved`: the host observation is stale, so nothing is known.
//!
//! No rule here has a tuned constant. All rates are measured over the last
//! observation interval:
//!
//! - what the host delivers per core is `1 − steal`;
//! - the foreground's demand is the guest time it occupied, its consumed
//!   CPU divided by `1 − steal` (a thread that ran the whole interval on a
//!   core that was stolen 80% of the time consumed 0.2 and wanted 1);
//! - a background thread can obtain `min(1 − steal, cpus·(1 − steal) −
//!   foreground demand, quota − foreground consumption)`, times the share
//!   of the interval in which the event thread was not behind; the cgroup
//!   quota (`cpu.max`) counts only where a level of the hierarchy sets one,
//!   and it is charged CPU consumed, not guest time occupied. Subtracting
//!   the demand, not the
//!   consumption, assumes the host's CPU allowance is shared by the whole
//!   instance; if it is per vCPU this understates what is free, which only
//!   makes background work yield more.
//!
//! A unit's CPU need is the thread CPU time its last completed run took. A
//! solve that published what its stages completed before their time or the
//! solver's resources ended them needs what that work shows: each stage's
//! CPU over the share it completed (`ReferenceSolveReport::cpu_need_ns`),
//! a bound from below. A run stopped for a resource does not measure the
//! need, it only bounds it from below, and it is not started again until
//! the host delivers more than it did to that run. The time a solve may take is the solver's own budget
//! (`ResourceLimitedWork::budget`), the same function its deadline is set
//! from, and inside it each stage's share follows the CPU it needed in the
//! last solve (`SolvePlan`).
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
        LazyLock, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

use super::resource_pressure;

/// The resource a deferred or stopped background unit was short of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Shortage {
    IngressBacklog,
    ObservationBacklog,
    ForegroundCpu,
    Steal,
    CpuQuota,
    Memory,
    Deadline,
    Unobserved,
}

const CAUSES: usize = 8;

impl Shortage {
    const ALL: [Self; CAUSES] = [
        Self::IngressBacklog, Self::ObservationBacklog, Self::ForegroundCpu, Self::Steal, Self::CpuQuota, Self::Memory, Self::Deadline,
        Self::Unobserved,
    ];

    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::IngressBacklog => "ingress_backlog",
            Self::ObservationBacklog => "observation_backlog",
            Self::ForegroundCpu => "foreground_cpu",
            Self::Steal => "steal",
            Self::CpuQuota => "cpu_quota",
            Self::Memory => "memory",
            Self::Deadline => "deadline",
            Self::Unobserved => "unobserved",
        }
    }

    fn from_code(code: u64) -> Option<Self> {
        Self::ALL.get(usize::try_from(code.checked_sub(1)?).ok()?).copied()
    }

    /// The host delivered too little CPU to the unit: more of it, not a
    /// different unit, is what a new attempt needs.
    fn is_cpu(self) -> bool {
        matches!(self, Self::IngressBacklog | Self::ObservationBacklog | Self::ForegroundCpu | Self::Steal | Self::CpuQuota)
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
    /// The published reference policy evaluated under a new cut's laws.
    ReferenceEvaluation,
    /// Encoding and writing a routine Core and learning checkpoint.
    Checkpoint,
    /// Encoding and writing `model_lifecycle.json`.
    LifecycleStatus,
    /// Encoding and writing `status.json`.
    StatusFile,
    /// Writing the public learner's operator status.
    LearningStatus,
}

const KINDS: usize = 9;

impl Kind {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::PublicFit => "public_fit",
            Self::PublicCatchUp => "public_catch_up",
            Self::ControlSolve => "control_solve",
            Self::FullReference => "full_reference",
            Self::ReferenceEvaluation => "reference_evaluation",
            Self::Checkpoint => "checkpoint",
            Self::LifecycleStatus => "lifecycle_status",
            Self::StatusFile => "status_file",
            Self::LearningStatus => "learning_status",
        }
    }
}

/// What a unit needs to be worth starting: the CPU time its last completed
/// run took and the wall time its solver may spend
/// (`ResourceLimitedWork::budget`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Need {
    pub cpu_ns: u64,
    pub budget_ns: u64,
}

type Counters<const N: usize> = [AtomicU64; N];

/// Deferral episodes by kind and cause. An episode lasts from the first
/// refusal of a kind until a unit of it is admitted or is no longer due;
/// each cause counts once in it, however often the causes alternate.
static DEFERRED: [Counters<CAUSES>; KINDS] = [const { [const { AtomicU64::new(0) }; CAUSES] }; KINDS];
/// The causes (bit `cause`) seen in each kind's current episode.
static EPISODE: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// The cause (index + 1) each kind is waiting on now; 0 when it is not.
static WAITING_ON: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// Units that started and were then refused a resource, by cause.
static STOPPED: Counters<CAUSES> = [const { AtomicU64::new(0) }; CAUSES];
/// Completed units, and the wall and CPU time of all units run.
static UNITS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
static UNIT_WALL_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
static UNIT_CPU_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
static LAST_WALL_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// 0 until a unit of the kind has completed with a measured CPU time.
static LAST_CPU_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// The CPU a unit of the kind needs (`need`): the last completed unit's,
/// or more where its stages ended short of their work (`short_of_need`);
/// 0 while unknown.
static NEED_CPU_NS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// Units of each kind that were stopped before they completed.
static STOPPED_UNITS: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// The rate (millionths of a core, plus one) the last unit of the kind
/// obtained when it was stopped for want of CPU, and that cause (index +
/// 1); 0 once a unit of the kind has completed.
static STOPPED_RATE: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
static STOPPED_CAUSE: Counters<KINDS> = [const { AtomicU64::new(0) }; KINDS];
/// Times the learning thread stood still inside a unit for the event
/// thread's backlog, and for how long.
static PAUSES: AtomicU64 = AtomicU64::new(0);
static PAUSED_NS: AtomicU64 = AtomicU64::new(0);
/// Age of the record at the head of the ingress queue when the event thread
/// last ended a turn without emptying it; 0 once a turn has emptied it.
static BACKLOG_AGE_NS: AtomicU64 = AtomicU64::new(0);
/// Core-clock lag of the observation thread when it last ended a pass short
/// of the records committed when the pass began; 0 once a pass reached them
/// or it waits for the commit path.
static OBSERVATION_LAG_NS: AtomicU64 = AtomicU64::new(0);
/// When the event thread fell behind (ns from `ORIGIN`, plus one; 0 while
/// it is not), and the time it has been behind in all.
static BEHIND_SINCE_NS: AtomicU64 = AtomicU64::new(0);
static BEHIND_TOTAL_NS: AtomicU64 = AtomicU64::new(0);
/// Share of the last observation interval the event thread was behind,
/// in millionths.
static BEHIND_PPM: AtomicU64 = AtomicU64::new(0);
/// When the learning thread's current job began to wait (ns from `ORIGIN`,
/// plus one); 0 when none waits.
static JOB_WAITING_SINCE_NS: AtomicU64 = AtomicU64::new(0);
static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
/// The learning thread, to wake when the backlog it stands still for ends.
/// Replaced when a learning host starts another one.
static LEARNER: Mutex<Option<std::thread::Thread>> = Mutex::new(None);
/// One rebuildable job at a time among the solver's reference work and
/// routine checkpoints. The event thread only ever tries it.
static SLOT: Mutex<()> = Mutex::new(());
/// The latest change in what a kind waits for, for the run log. A newer
/// note of a kind replaces an unread older one.
static NOTES: [Mutex<Option<String>>; KINDS] = [const { Mutex::new(None) }; KINDS];

thread_local! {
    static BACKGROUND_THREAD: Cell<bool> = const { Cell::new(false) };
    /// Resource refusals of running units on this thread, the last cause,
    /// and the time this thread stood still for the foreground.
    static STOPS: Cell<u64> = const { Cell::new(0) };
    static LAST_STOP: Cell<Option<Shortage>> = const { Cell::new(None) };
    static THREAD_PAUSED_NS: Cell<u64> = const { Cell::new(0) };
    /// Of that, the time stood still for the observation thread alone.
    static THREAD_OBSERVATION_PAUSED_NS: Cell<u64> = const { Cell::new(0) };
}

/// Nanoseconds since this process first measured anything here: the one
/// monotone origin of this module and of the host observer.
pub(super) fn elapsed_ns() -> u64 {
    u64::try_from(ORIGIN.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn note(kind: Kind, text: String) {
    *lock(&NOTES[kind as usize]) = Some(text);
}

/// A change in what background work waits for, for the run log.
pub(crate) fn take_note() -> Option<String> {
    NOTES.iter().find_map(|slot| slot.try_lock().ok()?.take())
}

/// The event thread reports each turn of its loop: the age of the record
/// at the head of its ingress queue if the turn ended without emptying the
/// queue, `None` if it read the queue empty.
pub(crate) fn event_turn(queued_age_ns: Option<u64>) {
    let age = queued_age_ns.map_or(0, |age| age.max(1));
    let previous = BACKLOG_AGE_NS.swap(age, SeqCst);
    if previous == 0 && age != 0 {
        BEHIND_SINCE_NS.store(elapsed_ns().saturating_add(1), SeqCst);
    } else if previous != 0 && age == 0 {
        if let Some(since) = BEHIND_SINCE_NS.swap(0, SeqCst).checked_sub(1) {
            BEHIND_TOTAL_NS.fetch_add(elapsed_ns().saturating_sub(since), SeqCst);
        }
        wake_learner();
    }
}

/// The observation thread reports each pass: its Core-clock lag if the pass
/// ended short of the records committed when it began, `None` if it reached
/// them or has nothing to take until the commit path goes on.
pub(crate) fn observation_turn(lag_ns: Option<u64>) {
    let lag = lag_ns.map_or(0, |lag| lag.max(1));
    if OBSERVATION_LAG_NS.swap(lag, SeqCst) != 0 && lag == 0 {
        wake_learner();
    }
}

/// A lock and a system call only on the turn that ends a backlog; a learning
/// thread still standing still for the other backlog parks again.
fn wake_learner() {
    if let Some(learner) = lock(&LEARNER).as_ref() {
        learner.unpark();
    }
}

fn backlog_age_ns() -> Option<u64> {
    Some(BACKLOG_AGE_NS.load(SeqCst)).filter(|&age| age != 0)
}

fn observation_lag_ns() -> Option<u64> {
    Some(OBSERVATION_LAG_NS.load(SeqCst)).filter(|&lag| lag != 0)
}

/// Where a replay of committed history off the event thread (the
/// observation thread reading the WAL, statistics being formed again)
/// yields: it replays real observations, so it waits only while memory is
/// short or the host is not observed, never for CPU.
pub(crate) fn wait_for_replay() {
    while resource_pressure::host_shortage().is_some_and(|cause| matches!(cause, Shortage::Memory | Shortage::Unobserved)) {
        std::thread::sleep(resource_pressure::OBSERVATION_INTERVAL);
    }
}

/// Time the event thread has been behind in all, through now.
#[cfg(target_os = "linux")]
fn behind_total_ns() -> u64 {
    let open = BEHIND_SINCE_NS.load(SeqCst).checked_sub(1).map_or(0, |since| elapsed_ns().saturating_sub(since));
    BEHIND_TOTAL_NS.load(SeqCst).saturating_add(open)
}

/// The host observer closes an observation interval of `interval_ns`:
/// `behind_before_ns` is `observe_interval`'s previous return value.
#[cfg(target_os = "linux")]
pub(super) fn observe_interval(behind_before_ns: u64, interval_ns: u64) -> u64 {
    let total = behind_total_ns();
    let behind = total.saturating_sub(behind_before_ns).min(interval_ns);
    let share = if interval_ns == 0 { 0 } else { u128::from(behind) * 1_000_000 / u128::from(interval_ns) };
    BEHIND_PPM.store(u64::try_from(share).unwrap_or(1_000_000), SeqCst);
    total
}

/// The learning thread: every unit it runs is background work. It enters
/// the idle scheduling class, below every other thread of the Trader
/// (the decision worker and the writers run at nice 19 in the normal
/// class), and registers for the per-thread CPU reading.
pub(crate) fn enter_learning_thread() {
    BACKGROUND_THREAD.with(|flag| flag.set(true));
    // A learning thread this one replaces no longer stands still.
    if let Some(earlier) = lock(&LEARNER).replace(std::thread::current()) {
        earlier.unpark();
    }
    #[cfg(target_os = "linux")]
    {
        // SAFETY: both calls act on the calling thread with plain values.
        let idle = unsafe {
            let parameters: libc::sched_param = std::mem::zeroed();
            libc::sched_setscheduler(0, libc::SCHED_IDLE, &parameters) == 0
        };
        IDLE_CLASS.store(if idle { 2 } else { 1 }, SeqCst);
        if !idle {
            super::lower_priority();
        }
    }
    resource_pressure::register_learning_thread();
}

/// The learning host is gone: its learning thread stops standing still for
/// a backlog and finishes what it runs; no job is sent to it after that.
pub(crate) fn release_learning_thread() {
    if let Some(learner) = lock(&LEARNER).take() {
        learner.unpark();
    }
}

/// Whether the calling thread is the registered learning thread.
fn registered_learner() -> bool {
    lock(&LEARNER).as_ref().is_some_and(|learner| learner.id() == std::thread::current().id())
}

/// Whether the learning thread entered the idle scheduling class: 0 not
/// attempted (off Linux, or no learning thread yet), 1 refused, 2 entered.
static IDLE_CLASS: AtomicU64 = AtomicU64::new(0);

/// Called inside background work wherever it can stand still: where a
/// solver asks for a buffer and between the objective evaluations of a fit.
/// On the learning thread it stands still while the event thread or the
/// observation thread has a backlog, until its host is gone; the caller
/// reads its own deadline again when this returns. Any other thread passes
/// straight on.
pub(crate) fn yield_to_foreground() {
    if !BACKGROUND_THREAD.with(Cell::get) || (backlog_age_ns().is_none() && observation_lag_ns().is_none()) {
        return;
    }
    let started = Instant::now();
    let mut observation_only_ns = 0u64;
    PAUSES.fetch_add(1, SeqCst);
    loop {
        let ingress = backlog_age_ns().is_some();
        if (!ingress && observation_lag_ns().is_none()) || !registered_learner() {
            break;
        }
        let parked = Instant::now();
        // `event_turn` and `observation_turn` unpark when a backlog ends;
        // a token set between this check and the park returns at once.
        std::thread::park();
        if !ingress {
            observation_only_ns = observation_only_ns
                .saturating_add(u64::try_from(parked.elapsed().as_nanos()).unwrap_or(u64::MAX));
        }
    }
    let paused = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    PAUSED_NS.fetch_add(paused, SeqCst);
    THREAD_PAUSED_NS.with(|total| total.set(total.get().saturating_add(paused)));
    THREAD_OBSERVATION_PAUSED_NS.with(|total| total.set(total.get().saturating_add(observation_only_ns.min(paused))));
}

/// A running unit on this thread was refused a resource: the units open on
/// it are stopped, not completed.
pub(crate) fn note_stopped(cause: Shortage) {
    if BACKGROUND_THREAD.with(Cell::get) {
        STOPPED[cause as usize].fetch_add(1, SeqCst);
        STOPS.with(|stops| stops.set(stops.get() + 1));
        LAST_STOP.with(|last| last.set(Some(cause)));
    }
}

/// The rate (millionths of a core) one background thread can obtain now,
/// with the measurements it came from; `None` when the host is not measured.
struct Rate {
    /// What one core delivers: `1 − steal`.
    delivered: u64,
    /// `min(delivered, cpus · delivered − foreground demand, quota −
    /// foreground consumption)`.
    spare: u64,
    /// `spare` without the cgroup quota.
    unquoted: u64,
    /// `spare` times the share of the interval the event thread kept up.
    obtainable: u64,
    cpu: resource_pressure::Cpu,
}

fn background_rate() -> Option<Rate> {
    Some(rate_of(resource_pressure::cpu()?, BEHIND_PPM.load(SeqCst)))
}

/// `background_rate` from one observation interval: the host's CPU readings
/// and the share of the interval the event thread was behind (millionths).
fn rate_of(cpu: resource_pressure::Cpu, behind_ppm: u64) -> Rate {
    let delivered = 1_000_000u64.saturating_sub(cpu.steal_ppm);
    let consumed = cpu.process_ppm.saturating_sub(cpu.learning_ppm);
    // Guest time the foreground occupied: with nothing delivered it cannot
    // be told from its consumption, and every core counts as wanted.
    let demand = if delivered == 0 {
        cpu.cpus.saturating_mul(1_000_000)
    } else {
        u64::try_from(u128::from(consumed) * 1_000_000 / u128::from(delivered)).unwrap_or(u64::MAX)
    };
    let unquoted = cpu.cpus.saturating_mul(delivered).saturating_sub(demand).min(delivered);
    let spare = cpu.quota_ppm.map_or(unquoted, |quota| unquoted.min(quota.saturating_sub(consumed)));
    let kept_up = 1_000_000u64.saturating_sub(behind_ppm.min(1_000_000));
    let obtainable = u64::try_from(u128::from(spare) * u128::from(kept_up) / 1_000_000).unwrap_or(0);
    Rate { delivered, spare, unquoted, obtainable, cpu }
}

/// Why a background unit may not start now, if it may not.
///
/// With a `need`, the unit must complete inside its budget at the rate
/// measured now. The cause is the first of these it would have fitted
/// without: the event thread's time behind, the cgroup CPU quota, the
/// foreground's CPU demand, the host's steal; if it fits none of these
/// ways, its own need exceeds its budget.
pub(crate) fn shortage(need: Option<Need>) -> Option<Shortage> {
    if let Some(cause) = resource_pressure::host_shortage() {
        return Some(cause);
    }
    if backlog_age_ns().is_some() {
        return Some(Shortage::IngressBacklog);
    }
    if observation_lag_ns().is_some() {
        return Some(Shortage::ObservationBacklog);
    }
    rate_shortage(&background_rate()?, need)
}

/// `shortage` at a measured rate.
fn rate_shortage(rate: &Rate, need: Option<Need>) -> Option<Shortage> {
    let cause_of = |fits: &dyn Fn(u64) -> bool| {
        if fits(rate.spare) {
            Shortage::IngressBacklog
        } else if fits(rate.unquoted) {
            Shortage::CpuQuota
        } else if fits(rate.delivered) {
            Shortage::ForegroundCpu
        } else if fits(1_000_000) {
            Shortage::Steal
        } else {
            Shortage::Deadline
        }
    };
    if rate.obtainable == 0 {
        // Nothing is left at all: named by what took the last of it. On a
        // whole core any unit obtains something, so `deadline` cannot be it.
        return Some(cause_of(&|rate| rate != 0));
    }
    let need = need?;
    // Wall time to deliver `cpu_ns` of CPU at `rate` millionths of a core.
    let completes_at = |rate: u64| {
        rate != 0 && u128::from(need.cpu_ns) * 1_000_000 < u128::from(need.budget_ns) * u128::from(rate)
    };
    (!completes_at(rate.obtainable)).then(|| cause_of(&completes_at))
}

/// A unit of `kind` was stopped for want of CPU and none has completed
/// since: another is worth starting only once the host delivers more than
/// that one obtained. Its need is not known, only that the CPU it got
/// before it was stopped was not enough.
pub(crate) fn stopped_shortage(kind: Kind) -> Option<Shortage> {
    let obtained = STOPPED_RATE[kind as usize].load(SeqCst).checked_sub(1)?;
    let cause = Shortage::from_code(STOPPED_CAUSE[kind as usize].load(SeqCst))?;
    (background_rate()?.obtainable <= obtained).then_some(cause)
}

/// The CPU need of `kind` against the solve budget `budget_ns`, once a
/// unit of the kind has completed (`Unit::short_of_need`).
pub(crate) fn need(kind: Kind, budget_ns: u64) -> Option<Need> {
    Some(Need { cpu_ns: Some(NEED_CPU_NS[kind as usize].load(SeqCst)).filter(|&cpu| cpu != 0)?, budget_ns })
}

/// Record that a unit of `kind` was not started for `cause`. Returns whether
/// the cause is new in the kind's current episode.
pub(crate) fn note_deferred(kind: Kind, cause: Shortage) -> bool {
    let at = kind as usize;
    WAITING_ON[at].store(cause as u64 + 1, SeqCst);
    let bit = 1u64 << (cause as u64);
    if EPISODE[at].fetch_or(bit, SeqCst) & bit != 0 {
        return false;
    }
    DEFERRED[at][cause as usize].fetch_add(1, SeqCst);
    true
}

/// A unit of `kind` starts, or none is due any more: its episode ends.
pub(crate) fn note_admitted(kind: Kind) {
    WAITING_ON[kind as usize].store(0, SeqCst);
    EPISODE[kind as usize].store(0, SeqCst);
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
    if let Some(cause) = shortage(need).or_else(|| stopped_shortage(kind)) {
        note_deferred(kind, cause);
        return None;
    }
    let slot = slot()?;
    note_admitted(kind);
    Some(slot)
}

/// `try_slot` with the unit's wall and CPU time measured until it ends.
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
    let mut causes = Vec::new();
    loop {
        let cause = if yields_to_foreground {
            shortage(None)
        } else {
            resource_pressure::host_shortage()
                .filter(|cause| matches!(cause, Shortage::Memory | Shortage::Unobserved))
        };
        let Some(cause) = cause else { break };
        if note_deferred(kind, cause) {
            if causes.is_empty() {
                note(kind, format!("background {} deferred: {} ({})", kind.name(), cause.name(), describe()));
            }
            causes.push(cause.name());
        }
        let _ = JOB_WAITING_SINCE_NS.compare_exchange(0, elapsed_ns().saturating_add(1), SeqCst, SeqCst);
        // The inputs of the refusal change with the next host observation.
        std::thread::sleep(resource_pressure::OBSERVATION_INTERVAL);
    }
    note_admitted(kind);
    if let Some(since) = JOB_WAITING_SINCE_NS.swap(0, SeqCst).checked_sub(1)
        && !causes.is_empty()
    {
        note(kind, format!(
            "background {} started after {} ms deferred by {}",
            kind.name(), elapsed_ns().saturating_sub(since) / 1_000_000, causes.join(", "),
        ));
    }
    lock(&SLOT)
}

use resource_pressure::thread_cpu_ns;

/// Wall and CPU time of one unit, and why it was stopped if it was.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Measured {
    pub wall: Duration,
    pub cpu_ns: Option<u64>,
    /// The unit did not complete: a resource was refused to it or to a unit
    /// inside it, for this cause.
    pub stopped: Option<Shortage>,
}

/// One background unit of work on the thread that runs it: its wall time
/// against the CPU time the thread received, recorded when it ends.
pub(crate) struct Unit {
    kind: Kind,
    started: Instant,
    cpu_started_ns: Option<u64>,
    stops_before: u64,
    paused_before_ns: u64,
    observation_paused_before_ns: u64,
    /// The need the work of a solve whose stages ended short shows.
    need_ns: Option<u64>,
    recorded: bool,
}

impl Unit {
    pub(crate) fn begin(kind: Kind) -> Self {
        Self {
            kind,
            started: Instant::now(),
            cpu_started_ns: thread_cpu_ns(),
            stops_before: STOPS.with(Cell::get),
            paused_before_ns: THREAD_PAUSED_NS.with(Cell::get),
            observation_paused_before_ns: THREAD_OBSERVATION_PAUSED_NS.with(Cell::get),
            need_ns: None,
            recorded: false,
        }
    }

    /// The solver returned without a result after `budget` of wall time
    /// since `started`: its deadline stopped it. The cause is what took the
    /// most of the unit's own wall time: the CPU it consumed itself (its
    /// need is then what did not fit: `deadline`), standing still for the
    /// event thread, CPU the hypervisor withheld (the steal share read now,
    /// applied to the time it was not standing still), or the rest, which
    /// the Trader's other threads took.
    pub(crate) fn overran(&self, started: Instant, budget: Duration) -> Option<Shortage> {
        if started.elapsed() < budget {
            return None;
        }
        let wall_ns = u64::try_from(self.started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let paused_ns = THREAD_PAUSED_NS.with(Cell::get).saturating_sub(self.paused_before_ns).min(wall_ns);
        let observation_ns = THREAD_OBSERVATION_PAUSED_NS.with(Cell::get)
            .saturating_sub(self.observation_paused_before_ns).min(paused_ns);
        let ingress_ns = paused_ns - observation_ns;
        let backlog = if observation_ns > ingress_ns { Shortage::ObservationBacklog } else { Shortage::IngressBacklog };
        let cause = match self.cpu_started_ns.zip(thread_cpu_ns()).map(|(from, to)| to.saturating_sub(from)) {
            // Without a CPU reading only the standing still is known.
            None if paused_ns > wall_ns - paused_ns => backlog,
            None => Shortage::Deadline,
            Some(cpu_ns) => {
                let runnable_ns = wall_ns - paused_ns;
                let steal_ppm = resource_pressure::cpu().map_or(0, |cpu| cpu.steal_ppm);
                let stolen_ns = u64::try_from(u128::from(runnable_ns) * u128::from(steal_ppm) / 1_000_000)
                    .unwrap_or(u64::MAX).min(runnable_ns.saturating_sub(cpu_ns));
                let preempted_ns = runnable_ns.saturating_sub(cpu_ns).saturating_sub(stolen_ns);
                // The first of equal shares, in this order.
                [
                    (cpu_ns, Shortage::Deadline),
                    (ingress_ns, Shortage::IngressBacklog),
                    (observation_ns, Shortage::ObservationBacklog),
                    (stolen_ns, Shortage::Steal),
                    (preempted_ns, Shortage::ForegroundCpu),
                ].into_iter().rev().max_by_key(|(share, _)| *share).map_or(Shortage::Deadline, |(_, cause)| cause)
            }
        };
        note_stopped(cause);
        Some(cause)
    }

    /// The solve published what its stages completed, some stage of it
    /// ended by its time or the solver's resources: the CPU the unit took
    /// is not its need. `need_ns`, what the completed work shows the whole
    /// solve needs (`ReferenceSolveReport::cpu_need_ns`), is the kind's need
    /// when it is more.
    pub(crate) fn short_of_need(&mut self, need_ns: Option<u64>) {
        self.need_ns = need_ns;
    }

    fn record(&mut self) -> Measured {
        self.recorded = true;
        let wall = self.started.elapsed();
        let cpu_ns = self.cpu_started_ns.zip(thread_cpu_ns()).map(|(from, to)| to.saturating_sub(from));
        let at = self.kind as usize;
        let wall_ns = u64::try_from(wall.as_nanos()).unwrap_or(u64::MAX);
        UNIT_WALL_NS[at].fetch_add(wall_ns, SeqCst);
        UNIT_CPU_NS[at].fetch_add(cpu_ns.unwrap_or(0), SeqCst);
        let stopped = (STOPS.with(Cell::get) != self.stops_before).then(|| LAST_STOP.with(Cell::get)).flatten();
        let refused = stopped;
        if stopped.is_some() {
            STOPPED_UNITS[at].fetch_add(1, SeqCst);
            // What the host delivered to a unit stopped for want of CPU; a
            // stop for memory, staleness or the unit's own need says nothing
            // about the rate another attempt requires.
            if let (Some(cause), Some(cpu_ns)) = (refused.filter(|cause| cause.is_cpu()), cpu_ns)
                && wall_ns != 0
            {
                let obtained = u128::from(cpu_ns) * 1_000_000 / u128::from(wall_ns);
                STOPPED_CAUSE[at].store(cause as u64 + 1, SeqCst);
                STOPPED_RATE[at].store(u64::try_from(obtained).unwrap_or(1_000_000).saturating_add(1), SeqCst);
            }
        } else {
            UNITS[at].fetch_add(1, SeqCst);
            LAST_WALL_NS[at].store(wall_ns, SeqCst);
            if let Some(cpu_ns) = cpu_ns {
                // 0 means "not measured": a completed unit used at least 1 ns.
                LAST_CPU_NS[at].store(cpu_ns.max(1), SeqCst);
                // A unit whose stages ended short of their work needs what
                // that work shows (`short_of_need`) when that is more.
                NEED_CPU_NS[at].store(self.need_ns.map_or(cpu_ns, |need| need.max(cpu_ns)).max(1), SeqCst);
            }
            STOPPED_RATE[at].store(0, SeqCst);
            STOPPED_CAUSE[at].store(0, SeqCst);
        }
        Measured { wall, cpu_ns, stopped }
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
    pub ingress_backlog: u64,
    pub observation_backlog: u64,
    pub foreground_cpu: u64,
    pub steal: u64,
    pub cpu_quota: u64,
    pub memory: u64,
    pub deadline: u64,
    pub unobserved: u64,
}

impl Causes {
    fn read(counters: &Counters<CAUSES>) -> Self {
        let count = |cause: Shortage| counters[cause as usize].load(SeqCst);
        Self {
            ingress_backlog: count(Shortage::IngressBacklog),
            observation_backlog: count(Shortage::ObservationBacklog),
            foreground_cpu: count(Shortage::ForegroundCpu),
            steal: count(Shortage::Steal),
            cpu_quota: count(Shortage::CpuQuota),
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
    /// Completed units; `last_*` are of the last of them.
    pub units: u64,
    /// Units stopped before they completed.
    pub stopped_units: u64,
    /// Wall and CPU time of all units, completed or stopped.
    pub wall_ns: u64,
    pub cpu_ns: u64,
    pub last_wall_ns: Option<u64>,
    pub last_cpu_ns: Option<u64>,
    /// The CPU a unit is admitted on (`need`): the last completed unit's,
    /// or more where its stages ended short of their work.
    pub need_cpu_ns: Option<u64>,
    /// The rate (cores) the last unit obtained when it was stopped for want
    /// of CPU; none starts until the host delivers more. `None` once a unit
    /// has completed.
    pub stopped_at_rate_cores: Option<f64>,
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
            stopped_units: STOPPED_UNITS[at].load(SeqCst),
            wall_ns: UNIT_WALL_NS[at].load(SeqCst),
            cpu_ns: UNIT_CPU_NS[at].load(SeqCst),
            last_wall_ns: (units != 0).then(|| LAST_WALL_NS[at].load(SeqCst)),
            last_cpu_ns: Some(LAST_CPU_NS[at].load(SeqCst)).filter(|&cpu| cpu != 0),
            need_cpu_ns: Some(NEED_CPU_NS[at].load(SeqCst)).filter(|&cpu| cpu != 0),
            stopped_at_rate_cores: STOPPED_RATE[at].load(SeqCst).checked_sub(1).map(cores),
            deferred: Causes::read(&DEFERRED[at]),
            waiting_on: Shortage::from_code(WAITING_ON[at].load(SeqCst)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Kinds {
    pub public_fit: KindStatus,
    pub public_catch_up: KindStatus,
    pub control_solve: KindStatus,
    pub full_reference: KindStatus,
    pub reference_evaluation: KindStatus,
    pub checkpoint: KindStatus,
    pub lifecycle_status: KindStatus,
    pub status_file: KindStatus,
    pub learning_status: KindStatus,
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
    /// Cores the host delivered, `cpus * (1 - steal_share)`, and no more
    /// than the cgroup CPU quota.
    pub available_cpu_cores: Option<f64>,
    /// The tightest cgroup CPU quota (`cpu.max`) over the Trader's
    /// hierarchy; `None` where no level sets one.
    pub cpu_quota_cores: Option<f64>,
    /// From `getrusage(RUSAGE_SELF)`: CPU rate of the whole Trader process.
    pub process_cpu_cores: Option<f64>,
    /// From `/proc/self/task/<tid>/stat`: CPU rate of the learning thread.
    pub background_cpu_cores: Option<f64>,
    /// Guest time the other threads occupied: their CPU rate over
    /// `1 - steal_share`.
    pub foreground_demand_cores: Option<f64>,
    /// Share of the last observation interval the event thread ended its
    /// turns with records still queued.
    pub ingress_behind_share: Option<f64>,
    /// The rate one background thread can obtain now.
    pub background_rate_cores: Option<f64>,
    /// CPU time the learning thread has consumed since it started.
    pub background_cpu_ns: Option<u64>,
    /// Whether the learning thread entered the idle scheduling class;
    /// `None` where that was not attempted.
    pub idle_scheduling_class: Option<bool>,
    pub memory_headroom_bytes: Option<u64>,
    pub memory_pressured: bool,
    pub cgroup_cpu_throttled: bool,
    /// Share of the last observation interval in which some task, and
    /// every task, stalled on I/O (`/proc/pressure/io` totals). Recorded;
    /// nothing is admitted against it.
    pub io_some_stalled_share: Option<f64>,
    pub io_full_stalled_share: Option<f64>,
    pub observation_stale: bool,
    /// Age of the record at the head of the ingress queue when the event
    /// thread last ended a turn without emptying it; `None` once a turn has.
    pub ingress_backlog_age_ns: Option<u64>,
    /// Core-clock lag of the observation thread when its last pass ended
    /// short of its records; `None` once a pass reached them.
    pub observation_backlog_lag_ns: Option<u64>,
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
    /// The CPU need and solve budget the last control solve was admitted on.
    pub solve_need_cpu_ns: Option<u64>,
    pub solve_budget_ns: Option<u64>,
}

fn cores(ppm: u64) -> f64 {
    ppm as f64 / 1e6
}

/// The measurements a refusal was decided on, for a log line.
pub(crate) fn describe() -> String {
    let host = match background_rate() {
        Some(rate) => format!(
            "{} cpus, steal {:.1}%, process {:.2} cores, learning thread {:.2} cores, event thread behind {:.1}% \
             of the interval, background rate {:.2} cores",
            rate.cpu.cpus, cores(rate.cpu.steal_ppm) * 100.0, cores(rate.cpu.process_ppm),
            cores(rate.cpu.learning_ppm), cores(BEHIND_PPM.load(SeqCst)) * 100.0, cores(rate.obtainable),
        ),
        None => "host CPU not measured".into(),
    };
    let host = match resource_pressure::cpu().and_then(|cpu| cpu.quota_ppm) {
        Some(quota) => format!("{host}, cgroup quota {:.2} cores", cores(quota)),
        None => host,
    };
    let host = match backlog_age_ns() {
        Some(age) => format!("{host}, oldest queued ingress record {} ms", age / 1_000_000),
        None => host,
    };
    match observation_lag_ns() {
        Some(lag) => format!("{host}, observation thread behind by {} ms of Core time", lag / 1_000_000),
        None => host,
    }
}

/// Fill everything this module measures; the host adds its solve requests.
pub(crate) fn status() -> BackgroundStatus {
    let rate = background_rate();
    let cpu = rate.as_ref().map(|rate| rate.cpu);
    let host = resource_pressure::host();
    BackgroundStatus {
        cpus: cpu.map(|cpu| cpu.cpus),
        steal_share: cpu.map(|cpu| cores(cpu.steal_ppm)),
        available_cpu_cores: cpu.map(|cpu| {
            let delivered = cpu.cpus.saturating_mul(1_000_000u64.saturating_sub(cpu.steal_ppm));
            cores(cpu.quota_ppm.map_or(delivered, |quota| delivered.min(quota)))
        }),
        cpu_quota_cores: cpu.and_then(|cpu| cpu.quota_ppm).map(cores),
        process_cpu_cores: cpu.map(|cpu| cores(cpu.process_ppm)),
        background_cpu_cores: cpu.map(|cpu| cores(cpu.learning_ppm)),
        foreground_demand_cores: rate.as_ref().filter(|rate| rate.delivered != 0).map(|rate| {
            cores(rate.cpu.process_ppm.saturating_sub(rate.cpu.learning_ppm)) / cores(rate.delivered)
        }),
        ingress_behind_share: cpu.map(|_| cores(BEHIND_PPM.load(SeqCst))),
        background_rate_cores: rate.as_ref().map(|rate| cores(rate.obtainable)),
        background_cpu_ns: resource_pressure::learning_thread_cpu_ns(),
        idle_scheduling_class: match IDLE_CLASS.load(SeqCst) {
            0 => None,
            entered => Some(entered == 2),
        },
        memory_headroom_bytes: host.memory_headroom_bytes,
        memory_pressured: host.memory_pressured,
        cgroup_cpu_throttled: host.cpu_throttled,
        io_some_stalled_share: host.io_stalled_ppm.map(|(some, _)| cores(some)),
        io_full_stalled_share: host.io_stalled_ppm.map(|(_, full)| cores(full)),
        observation_stale: host.stale,
        ingress_backlog_age_ns: backlog_age_ns(),
        observation_backlog_lag_ns: observation_lag_ns(),
        kinds: Kinds {
            public_fit: KindStatus::read(Kind::PublicFit),
            public_catch_up: KindStatus::read(Kind::PublicCatchUp),
            control_solve: KindStatus::read(Kind::ControlSolve),
            full_reference: KindStatus::read(Kind::FullReference),
            reference_evaluation: KindStatus::read(Kind::ReferenceEvaluation),
            checkpoint: KindStatus::read(Kind::Checkpoint),
            lifecycle_status: KindStatus::read(Kind::LifecycleStatus),
            status_file: KindStatus::read(Kind::StatusFile),
            learning_status: KindStatus::read(Kind::LearningStatus),
        },
        stopped: Causes::read(&STOPPED),
        foreground_pauses: PAUSES.load(SeqCst),
        foreground_paused_ns: PAUSED_NS.load(SeqCst),
        oldest_pending_request_age_ns: JOB_WAITING_SINCE_NS.load(SeqCst).checked_sub(1)
            .map(|since| elapsed_ns().saturating_sub(since)),
        solve_requests_merged: 0,
        solve_need_cpu_ns: None,
        solve_budget_ns: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cpu(cpus: u64, steal_ppm: u64, process_ppm: u64, learning_ppm: u64, quota_ppm: Option<u64>) -> resource_pressure::Cpu {
        resource_pressure::Cpu { cpus, steal_ppm, process_ppm, learning_ppm, quota_ppm }
    }

    /// A solve of 0.3 s of CPU with a 1 s budget.
    const NEED: Need = Need { cpu_ns: 300_000_000, budget_ns: 1_000_000_000 };

    #[test]
    fn the_cgroup_quota_caps_what_background_work_obtains() {
        // Two idle cores, but a quota of 1.2 cores of which the foreground
        // consumes 1: 0.2 of a core is left, short of the 0.3 the solve needs.
        let quoted = rate_of(cpu(2, 0, 1_000_000, 0, Some(1_200_000)), 0);
        assert_eq!((quoted.unquoted, quoted.spare, quoted.obtainable), (1_000_000, 200_000, 200_000));
        assert_eq!(rate_shortage(&quoted, Some(NEED)), Some(Shortage::CpuQuota));
        // Without the quota the same host admits it.
        let unquoted = rate_of(cpu(2, 0, 1_000_000, 0, None), 0);
        assert_eq!(rate_shortage(&unquoted, Some(NEED)), None);
        // The quota charges consumption, not guest time: under 50% steal the
        // foreground occupies 2 cores' guest time but consumes 1.
        let stolen = rate_of(cpu(8, 500_000, 1_000_000, 0, Some(1_500_000)), 0);
        assert_eq!(stolen.spare, 500_000);
        assert_eq!(rate_shortage(&stolen, Some(NEED)), None);
    }

    #[test]
    fn steal_and_the_foreground_are_named_apart() {
        // Steal 80% on one core: 0.2 of a core delivered, the foreground idle.
        let stolen = rate_of(cpu(1, 800_000, 0, 0, None), 0);
        assert_eq!(rate_shortage(&stolen, Some(NEED)), Some(Shortage::Steal));
        // Two cores without steal, the foreground occupying 1.8 of them.
        let busy = rate_of(cpu(2, 0, 1_800_000, 0, None), 0);
        assert_eq!(rate_shortage(&busy, Some(NEED)), Some(Shortage::ForegroundCpu));
        // The event thread behind 80% of the interval on an idle host.
        let behind = rate_of(cpu(2, 0, 0, 0, None), 800_000);
        assert_eq!(rate_shortage(&behind, Some(NEED)), Some(Shortage::IngressBacklog));
        // A need no core completes within its budget.
        let whole = rate_of(cpu(2, 0, 0, 0, None), 0);
        assert_eq!(rate_shortage(&whole, Some(Need { cpu_ns: 2_000_000_000, ..NEED })), Some(Shortage::Deadline));
    }

    #[test]
    fn a_solve_stopped_short_is_admitted_on_the_need_its_work_shows() {
        let kind = Kind::LearningStatus;
        let mut unit = Unit::begin(kind);
        let started = Instant::now();
        let mut spin = 0u64;
        while started.elapsed() < Duration::from_millis(5) {
            spin = std::hint::black_box(spin.wrapping_add(1));
        }
        let need_ns = 10_000_000_000;
        unit.short_of_need(Some(need_ns));
        let measured = unit.end();
        if let Some(cpu_ns) = measured.cpu_ns {
            assert_eq!(need(kind, 1).map(|need| need.cpu_ns), Some(need_ns));
            assert_eq!(LAST_CPU_NS[kind as usize].load(SeqCst), cpu_ns.max(1));
        }
    }
}
