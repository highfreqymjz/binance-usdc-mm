//! The running host's resources, read from `/proc` and the cgroup files by
//! one observer thread, the Trader's only reader of them: host CPU and
//! steal, the CPU the Trader and its learning thread consume, resident and
//! available memory, pressure stalls (CPU, memory, I/O), cgroup memory
//! bounds and CPU throttling. The run log's resource counters (#408) are
//! this observer's cumulative readings (`sample`). Admission of rebuildable
//! numerical work against them is in `background`. Required evidence
//! persistence and incremental WAL consumption bypass these gates.

use super::background::Shortage;

#[cfg(target_os = "linux")]
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        Once,
        atomic::{AtomicBool, AtomicU64, Ordering::SeqCst},
    },
    time::Instant,
};

/// How often the observer reads the host files. An engineering sampling
/// period, not a contract quantity and not measured: the kernel counts CPU
/// in 10 ms ticks, so one interval resolves a CPU share to 4%.
pub(super) const OBSERVATION_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
/// A reading older than this many observation intervals is not current:
/// the observer itself did not get to run, and nothing is claimed from it.
#[cfg(target_os = "linux")]
const MAXIMUM_MISSED_OBSERVATIONS: u32 = 4;

#[cfg(target_os = "linux")]
static OBSERVER_START: Once = Once::new();
/// Published together so a reader cannot spend a new headroom reading
/// against the previous observation's generation. No I/O under this lock.
#[cfg(target_os = "linux")]
struct MemoryWindow {
    generation: u64,
    /// Measured host/cgroup headroom: what the ingress queues are admitted
    /// against (their own growth is accounted by `IngressBytes`).
    headroom: Option<u64>,
    /// What solver buffers may take of `headroom`: less the page cache that
    /// is not reclaimable without I/O (`Dirty` + `Writeback`) and less the
    /// largest growth of the process the solver admission did not account
    /// (`UNADMITTED_GROWTH_PEAK`): learning fits, checkpoint encoding,
    /// queues and other threads allocate beside the solver and must still
    /// find that much room when the solver has taken its share (Tokyo
    /// 2026-12-14 03:02: solver admissions held the host at ~150 MB
    /// MemAvailable for ten minutes until an ordinary allocation of the
    /// learning thread hit the global OOM killer).
    solver_headroom: Option<u64>,
    pressured: bool,
    /// Debits against the current reading only.
    solver_bytes: u64,
    /// Gross admissions during the observer's unlocked host reads. They
    /// may be newer than the sampled cgroup or MemAvailable value.
    during_sample: Option<u64>,
    /// The first admission fixes an independent ceiling for overlapping
    /// scopes. Sampling cannot refund untouched pages to another solver.
    live_bytes: u64,
    live_ceiling: u64,
    expires_ms: u64,
}

#[cfg(target_os = "linux")]
static MEMORY: std::sync::Mutex<MemoryWindow> = std::sync::Mutex::new(MemoryWindow {
    generation: 0, headroom: None, solver_headroom: None, pressured: false, solver_bytes: 0, during_sample: None, live_bytes: 0, live_ceiling: 0, expires_ms: 0,
});

#[cfg(target_os = "linux")]
fn memory_window() -> std::sync::MutexGuard<'static, MemoryWindow> {
    MEMORY.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(target_os = "linux")]
static CPU_THROTTLED: AtomicBool = AtomicBool::new(false);
/// The tightest cgroup CPU quota over this process's hierarchy (`cpu.max`),
/// in millionths of a core, plus one; 0 where no level sets one.
#[cfg(target_os = "linux")]
static CPU_QUOTA_PPM: AtomicU64 = AtomicU64::new(0);
/// Share of the last observation interval in which some task, and every
/// task, waited for I/O (`/proc/pressure/io` totals), in millionths, plus
/// one; 0 while not measured.
#[cfg(target_os = "linux")]
static IO_SOME_PPM: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static IO_FULL_PPM: AtomicU64 = AtomicU64::new(0);
/// The cumulative readings of the last observation, for the run log.
#[cfg(target_os = "linux")]
static CUMULATIVE: std::sync::Mutex<Option<crate::runlog::ResourceSample>> = std::sync::Mutex::new(None);
/// The largest resident size observed since the run log last took it.
#[cfg(target_os = "linux")]
static RSS_WINDOW_PEAK: AtomicU64 = AtomicU64::new(0);
/// Resident size at the previous observation (0 before the first).
#[cfg(target_os = "linux")]
static LAST_RSS: AtomicU64 = AtomicU64::new(0);
/// The largest growth of the resident size over one observation interval
/// beyond the solver bytes admitted in that interval, over the run: the
/// measured concurrent demand outside solver admission. A solver buffer
/// touched later than admitted, or larger than reserved, also lands here,
/// which can only lower the solver's share (the safe direction).
#[cfg(target_os = "linux")]
static UNADMITTED_GROWTH_PEAK: AtomicU64 = AtomicU64::new(0);
/// CPU readings of the last observation interval; `CPUS` is 0 until two
/// samples of `/proc/stat` and `/proc/self/stat` exist.
#[cfg(target_os = "linux")]
static CPUS: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static STEAL_PPM: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static PROCESS_PPM: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static LEARNING_PPM: AtomicU64 = AtomicU64::new(0);
/// Kernel thread id of the learning thread; 0 until it registers.
#[cfg(target_os = "linux")]
static LEARNING_TID: AtomicU64 = AtomicU64::new(0);
/// CPU time of the learning thread since it started, plus one; 0 unread.
#[cfg(target_os = "linux")]
static LEARNING_CPU_NS: AtomicU64 = AtomicU64::new(0);
/// Incremented by every observation.
#[cfg(target_os = "linux")]
static SAMPLES: AtomicU64 = AtomicU64::new(0);

use std::cell::Cell;
thread_local! {
    // Last sample, admissions in that sample, total held by this scope.
    static SOLVER_RESERVED: Cell<Option<(u64, u64, u64)>> = const { Cell::new(None) };
}

/// Driver admission/lease ceiling, including during the first window.
static APPLICATION_CEILING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn set_application_ceiling(ns: u64) {
    APPLICATION_CEILING.store(ns, std::sync::atomic::Ordering::Release);
}

/// CPU ns per queue filter entry, as f64 bits (0 while unmeasured): the
/// mean of the batch the budget in force was formed from, the same rate
/// that budget's work divides by; before any budget, the latest probe.
static QUEUE_FILTER_NS_PER_UNIT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The moments of one series of measurements, in order: count, mean,
/// variance, lag-1 autocorrelation and minimum. Sums are kept about the
/// series' first value (`shift`) for precision; the lag-1 sum needs the
/// order, so a batch merges only with the one that follows it.
#[derive(Clone, Copy)]
struct Moments {
    n: u64,
    shift: f64,
    /// Σ y, Σ y², Σ_{t≥2} y_t·y_{t−1} for y = x − shift.
    s1: f64,
    s2: f64,
    s12: f64,
    first: f64,
    last: f64,
    min: f64,
}

impl Moments {
    const EMPTY: Self = Self { n: 0, shift: 0.0, s1: 0.0, s2: 0.0, s12: 0.0, first: 0.0, last: 0.0, min: f64::INFINITY };

    fn push(&mut self, x: f64) {
        if self.n == 0 {
            self.shift = x;
        }
        let y = x - self.shift;
        if self.n > 0 {
            self.s12 += y * self.last;
        } else {
            self.first = y;
        }
        self.n += 1;
        self.s1 += y;
        self.s2 += y * y;
        self.last = y;
        self.min = self.min.min(x);
    }

    fn mean(&self) -> f64 {
        self.shift + self.s1 / self.n.max(1) as f64
    }

    /// `later`, the batch measured right after this one, appended.
    fn merged(&self, later: &Self) -> Self {
        if self.n == 0 || later.n == 0 {
            return if self.n == 0 { *later } else { *self };
        }
        // `later` about this batch's shift: y' = y + d.
        let (d, m) = (later.shift - self.shift, later.n as f64);
        Self {
            n: self.n + later.n,
            shift: self.shift,
            s1: self.s1 + later.s1 + m * d,
            s2: self.s2 + later.s2 + 2.0 * d * later.s1 + m * d * d,
            s12: self.s12 + self.last * (later.first + d)
                + later.s12 + d * (2.0 * later.s1 - later.first - later.last) + (m - 1.0) * d * d,
            first: self.first,
            last: later.last + d,
            min: self.min.min(later.min),
        }
    }

    /// The lag-1 autocorrelation of the series, in [−1, 1]; None below
    /// three samples or for a constant series.
    fn autocorrelation(&self) -> Option<f64> {
        let (n, centered) = self.centered().filter(|(_, centered)| *centered > 0.0)?;
        let mean = self.s1 / n;
        let lagged = self.s12 - mean * (2.0 * self.s1 - self.first - self.last) + (n - 1.0) * mean * mean;
        Some((lagged / centered).clamp(-1.0, 1.0))
    }

    /// The count and Σ (y − ȳ)² (0 for a constant series), from three
    /// samples on.
    fn centered(&self) -> Option<(f64, f64)> {
        let n = self.n as f64;
        (self.n >= 3).then(|| (n, (self.s2 - self.s1 * self.s1 / n).max(0.0)))
    }

    /// The squared standard error of the mean at lag-1 autocorrelation
    /// `rho`: the sample variance over the effective sample size
    /// n(1 − ρ)/(1 + ρ), at most n. Successive measurements of a slowly
    /// drifting host are far from independent.
    fn mean_variance(&self, rho: f64) -> Option<f64> {
        let (n, centered) = self.centered()?;
        let effective = (n * (1.0 - rho) / (1.0 + rho)).min(n);
        (effective > 0.0).then(|| centered / (n - 1.0) / effective)
    }

    /// Whether `later`'s mean lies above this batch's by more than z times
    /// the standard error of the difference (one-sided). Both standard
    /// errors take the autocorrelation of the two batches as one series
    /// (`later` measured right after this one): a short batch alone would
    /// estimate it far too low (0 for a constant series). None while either
    /// batch has fewer than three samples.
    fn exceeded_by(&self, later: &Self, z: f64) -> Option<bool> {
        let rho = self.merged(later).autocorrelation().unwrap_or(0.0);
        let spread = (self.mean_variance(rho)? + later.mean_variance(rho)?).sqrt();
        Some(later.mean() - self.mean() > z * spread)
    }
}

/// The queue filter measurements, each a pair (CPU ns per entry, one sample
/// per probe; live entries the memory admits, one sample per budget
/// evaluation): `reference`, the batch the budget in force was formed from,
/// and `since`, the samples taken after it. `measured_share`: whether that
/// budget's time share came from a measured P99 of the rest of the
/// application (else the admission ceiling).
struct QueueFilterSamples {
    reference: (Moments, Moments),
    since: (Moments, Moments),
    measured_share: Option<bool>,
    /// The Core's filter refusals per tracked order at the last evaluation
    /// (`ExecutionBelief::filter_refusals`), and their increase since the
    /// reference was formed, orders that left included.
    refusals_seen: std::collections::BTreeMap<mm_core::joint::control::OrderKey, u64>,
    refusals_since: u64,
    /// The same for the filter evaluations (`ExecutionBelief::filter_counts`).
    evaluations_seen: std::collections::BTreeMap<mm_core::joint::control::OrderKey, u64>,
}

static QUEUE_FILTER_SAMPLES: std::sync::Mutex<QueueFilterSamples> = std::sync::Mutex::new(QueueFilterSamples {
    reference: (Moments::EMPTY, Moments::EMPTY),
    since: (Moments::EMPTY, Moments::EMPTY),
    measured_share: None,
    refusals_seen: std::collections::BTreeMap::new(),
    refusals_since: 0,
    evaluations_seen: std::collections::BTreeMap::new(),
});

/// Every expansion refusal the Core reported since this process started,
/// summed over orders as they rose (orders that left included).
static QUEUE_FILTER_REFUSALS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `QUEUE_FILTER_REFUSALS`, for the lifecycle status.
pub(crate) fn queue_filter_refusals() -> u64 {
    QUEUE_FILTER_REFUSALS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Every filter evaluation of an order the Core reported since this
/// process started, summed over orders as they rose: the denominator of
/// the FIFO resource refusal rate (closeout §9).
static QUEUE_FILTER_EVALUATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `QUEUE_FILTER_EVALUATIONS`, for the lifecycle status.
pub(crate) fn queue_filter_evaluations() -> u64 {
    QUEUE_FILTER_EVALUATIONS.load(std::sync::atomic::Ordering::Relaxed)
}

/// Refusals per evaluation since this process started; None before any
/// evaluation was reported.
pub(crate) fn queue_filter_refusal_rate() -> Option<f64> {
    let evaluations = queue_filter_evaluations();
    (evaluations > 0).then(|| queue_filter_refusals() as f64 / evaluations as f64)
}

/// Probes that measured a CPU time per entry since this process started.
static QUEUE_FILTER_PROBES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `QUEUE_FILTER_PROBES`: while 0, no probe has formed an entry yet.
pub(crate) fn queue_filter_probes() -> u64 {
    QUEUE_FILTER_PROBES.load(std::sync::atomic::Ordering::Relaxed)
}

fn queue_filter_samples() -> std::sync::MutexGuard<'static, QueueFilterSamples> {
    QUEUE_FILTER_SAMPLES.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Budget evaluations at which the live entries the memory admits bound
/// the work of one event (`work` clamped to `states`).
static QUEUE_FILTER_STATES_BINDING: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `QUEUE_FILTER_STATES_BINDING`, for the lifecycle status.
pub(crate) fn queue_filter_states_binding() -> u64 {
    QUEUE_FILTER_STATES_BINDING.load(std::sync::atomic::Ordering::Relaxed)
}

/// Record one probe: `units` entries formed in `cpu_ns` of thread CPU time.
pub(crate) fn record_queue_filter_probe(units: u64, cpu_ns: u64) {
    if units > 0 && cpu_ns > 0 {
        let per_unit = cpu_ns as f64 / units as f64;
        let mut samples = queue_filter_samples();
        if samples.measured_share.is_none() {
            QUEUE_FILTER_NS_PER_UNIT.store(per_unit.to_bits(), std::sync::atomic::Ordering::Release);
        }
        samples.since.0.push(per_unit);
        QUEUE_FILTER_PROBES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The measured CPU ns per queue filter entry, if a probe measured it.
pub(crate) fn queue_filter_ns_per_unit() -> Option<f64> {
    let bits = QUEUE_FILTER_NS_PER_UNIT.load(std::sync::atomic::Ordering::Acquire);
    (bits != 0).then(|| f64::from_bits(bits)).filter(|ns| ns.is_finite() && *ns > 0.0)
}

/// The application time of one record less its queue filter expansion, for
/// `Stage::ApplyBesidesQueueFilter` (the session records it at the SessionApply
/// timing point): `apply_ns` − `units` × the measured ns per entry, `units`
/// the entries that record formed (the difference of the Core's cumulative
/// count). None before a probe measured the rate.
pub(crate) fn apply_besides_queue_filter_ns(apply_ns: u64, units: u64) -> Option<u64> {
    let filter_ns = (units as f64 * queue_filter_ns_per_unit()?).round();
    Some(apply_ns.saturating_sub(filter_ns.min(u64::MAX as f64) as u64))
}

#[cfg(target_os = "linux")]
impl MemoryWindow {
    fn solver_room(&self) -> Option<u64> {
        // Resident buffers already reduce measured availability. Bound
        // both views independently instead of subtracting them twice.
        let fresh = self.solver_headroom?.saturating_sub(self.solver_bytes);
        Some(if self.live_bytes == 0 { fresh } else {
            fresh.min(self.live_ceiling.saturating_sub(self.live_bytes))
        })
    }
}

/// Measured host/cgroup headroom less active solver reservations.
/// Unavailable when the sample has expired or reports memory pressure.
pub(crate) fn unreserved_memory_headroom() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let window = memory_window();
        (elapsed_ms() < window.expires_ms && !window.pressured)
            .then_some(window.solver_room()?)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let measured = measured_memory_headroom()?;
        Some(native_reservations().room(measured))
    }
}

/// Fresh generation and measured queue headroom. A stale observation
/// cannot increase the queues' previously granted entitlement.
pub(crate) fn ingress_memory() -> Option<(u64, u64)> {
    #[cfg(target_os = "linux")]
    {
        let window = memory_window();
        if window.pressured || window.headroom == Some(0) {
            return Some((window.generation, 0));
        }
        (elapsed_ms() < window.expires_ms).then_some((window.generation, window.headroom?))
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Native observation at every admission.
        Some((0, measured_memory_headroom().unwrap_or(0)))
    }
}

#[cfg(not(target_os = "linux"))]
fn measured_memory_headroom() -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        // Count only currently free pages. No entitlement to reclaimable
        // caches or to the installed physical memory is assumed.
        use std::sync::OnceLock;
        static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
        // SAFETY: the process owns this host send right for its lifetime.
        #[allow(deprecated)] // libc exposes this Darwin ABI but recommends an additional binding crate.
        let port = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
        let mut info = std::mem::MaybeUninit::<libc::vm_statistics64>::uninit();
        let mut count = libc::HOST_VM_INFO64_COUNT;
        // SAFETY: HOST_VM_INFO64 writes the matching structure, checked
        // for both return code and number of words before reading.
        let result = unsafe {
            libc::host_statistics64(port, libc::HOST_VM_INFO64, info.as_mut_ptr().cast(), &mut count)
        };
        if result != libc::KERN_SUCCESS || count != libc::HOST_VM_INFO64_COUNT {
            return None;
        }
        // SAFETY: successful full write above; sysconf takes no pointer.
        let free = unsafe { info.assume_init().free_count };
        let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok()?;
        u64::from(free).checked_mul(page)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Sustained throughput budget under the driver's protection ceiling.
/// During startup the ceiling alone bounds probes. No positive remainder
/// means Unknown, never a free or unlimited FIFO expansion.
fn remaining_share(ceiling: u64, interval: Option<u64>, other: Option<u64>) -> Option<u64> {
    interval.unwrap_or(ceiling).min(ceiling).checked_sub(other.unwrap_or(0)).filter(|&ns| ns > 0)
}

pub(crate) fn queue_filter_share_ns(other_apply_p99_ns: Option<u64>) -> Option<u64> {
    remaining_share(APPLICATION_CEILING.load(std::sync::atomic::Ordering::Acquire),
        crate::runlog::application_interval_ns(), other_apply_p99_ns)
}

#[test]
fn queue_time_tracks_record_pressure_and_respects_admission() {
    assert_eq!(remaining_share(100, None, None), Some(100));
    assert_eq!(remaining_share(100, Some(200), Some(30)), Some(70));
    assert_eq!(remaining_share(100, Some(60), Some(30)), Some(30));
    assert_eq!(remaining_share(100, Some(30), Some(30)), None);
    assert_eq!(remaining_share(0, None, None), None);
}

/// The queue filter budget a model is published with (#819), from measured
/// quantities only, formed from a batch of samples: work = the time share
/// (`queue_filter_share_ns`) over the batch's mean CPU ns per entry;
/// states = floor(B / bytes per entry) at the smallest memory B the batch
/// measured (the conservative bound); work never above states (counted).
/// None while a batch lacks either measurement or leaves no room: the queue
/// law is then Unknown in the Core.
///
/// `published`: the budget of the model in force. Every new budget costs a
/// model rebuild and a full control solve, so it is replaced only when it
/// is unsafe or plainly too tight, not when the measurements merely move:
/// - unsafe, checked first and without any standard error: a memory
///   sample since admits fewer live entries than the published work (the
///   live bound one event reaches);
/// - unsafe: the work the time share now leaves falls below the published
///   work even at the reference's lowest credible CPU ns per entry (mean −
///   z·SE), or the CPU ns per entry since lies significantly above the
///   reference's;
/// - too tight: the Core refused expansions since (`refusals`, per order,
///   counted as they rise, orders that left included) and the
///   measurements since are significantly wider (more memory or fewer ns
///   per entry).
/// "Significantly": one-sided, the mean difference beyond one standard
/// error (the moment estimate of a moved mean,
/// `statistics::departure_identified` with one degree), each standard error
/// on its effective sample size (`Moments::mean_variance`). It is also formed again when its
/// time share changes source (closed window or startup). While the reference
/// has fewer than three samples of either quantity, the samples since join
/// it and the budget stays. None when the rest of an event's application
/// leaves the queue filter no time.
pub(crate) fn queue_filter_budget(
    other_apply_p99_ns: Option<u64>,
    published: Option<mm_core::control::model::QueueFilterBudget>,
    counts: impl Iterator<Item = (mm_core::joint::control::OrderKey, u64, u64)>,
) -> Option<mm_core::control::model::QueueFilterBudget> {
    use mm_core::control::model::QueueFilterBudget;
    let bytes = u64::try_from(QueueFilterBudget::bytes_per_state()).ok().filter(|b| *b > 0)?;
    let share_ns = queue_filter_share_ns(other_apply_p99_ns);
    let measured_share = other_apply_p99_ns.is_some();
    let form = |(ns, states): &(Moments, Moments)| -> Option<QueueFilterBudget> {
        let share_ns = share_ns?;
        let ns_mean = ns.mean();
        if ns.n == 0 || states.n == 0 || !(ns_mean.is_finite() && ns_mean > 0.0) || !states.min.is_finite() {
            return None;
        }
        let states = states.min.max(0.0).floor().min(u64::MAX as f64) as u64;
        let work = (share_ns as f64 / ns_mean).floor().min(u64::MAX as f64) as u64;
        // One event cannot form more entries than may live at once: where
        // the memory admits fewer, it binds the work too (counted).
        if work > states {
            QUEUE_FILTER_STATES_BINDING.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
        let budget = QueueFilterBudget { states, work: work.min(states) };
        budget.validate().ok().map(|()| budget)
    };
    let mut samples = queue_filter_samples();
    if let Some(memory) = unreserved_memory_headroom() {
        samples.since.1.push((memory / bytes) as f64);
    }
    // Refusals per order: each order's rise since the last evaluation.
    let mut seen = std::collections::BTreeMap::new();
    let mut evaluated = std::collections::BTreeMap::new();
    let mut risen = 0u64;
    let mut evaluations = 0u64;
    for (key, count, evaluation) in counts {
        risen = risen.saturating_add(count.saturating_sub(samples.refusals_seen.get(&key).copied().unwrap_or(0)));
        evaluations = evaluations.saturating_add(
            evaluation.saturating_sub(samples.evaluations_seen.get(&key).copied().unwrap_or(0)));
        seen.insert(key, count);
        evaluated.insert(key, evaluation);
    }
    samples.refusals_seen = seen;
    samples.evaluations_seen = evaluated;
    samples.refusals_since = samples.refusals_since.saturating_add(risen);
    QUEUE_FILTER_REFUSALS.fetch_add(risen, std::sync::atomic::Ordering::Relaxed);
    QUEUE_FILTER_EVALUATIONS.fetch_add(evaluations, std::sync::atomic::Ordering::Relaxed);
    let adopt = |samples: &mut QueueFilterSamples, batch: (Moments, Moments)| {
        let budget = form(&batch)?;
        samples.reference = batch;
        samples.since = (Moments::EMPTY, Moments::EMPTY);
        samples.measured_share = Some(measured_share);
        samples.refusals_since = 0;
        QUEUE_FILTER_NS_PER_UNIT.store(batch.0.mean().to_bits(), std::sync::atomic::Ordering::Release);
        Some(budget)
    };
    let whole = (samples.reference.0.merged(&samples.since.0), samples.reference.1.merged(&samples.since.1));
    let Some(published) = published else { return adopt(&mut samples, whole) };
    // The rest of an event's application leaves the filter no time: no
    // budget is safe.
    let Some(share_ns) = share_ns else { return None };
    // Its time share came from the other source: form it again from all
    // samples so far.
    if samples.measured_share != Some(measured_share) {
        return adopt(&mut samples, whole);
    }
    let (reference, since) = (samples.reference, samples.since);
    // Formed from the samples since when they hold three of each quantity,
    // else from the whole batch, so the new reference can be tested against.
    let renewal = if since.0.n >= 3 && since.1.n >= 3 { since } else { whole };
    // Memory first: it needs no standard error.
    if since.1.n > 0 && since.1.min < published.work as f64 {
        return adopt(&mut samples, renewal);
    }
    // The reference carries no standard error yet: the samples since join
    // it, and the budget stays (rebuilding on every sample of a tiny batch
    // would cost a full solve each).
    if reference.0.n < 3 || reference.1.n < 3 {
        // A pressure increase cannot wait for the variance estimate.
        if form(&whole).is_none_or(|budget| budget.work < published.work) {
            return adopt(&mut samples, whole);
        }
        samples.reference = whole;
        samples.since = (Moments::EMPTY, Moments::EMPTY);
        return Some(published);
    }
    // One standard error: a single standardized departure identifies a
    // moved measurement exactly when its square exceeds its expectation 1
    // (`statistics::departure_identified`, the moment estimate), no level.
    let z = 1.0;
    // The work the current share leaves at the reference's lowest credible
    // ns per entry.
    let credible_ns = reference.0.mean()
        - z * reference.0.mean_variance(reference.0.autocorrelation().unwrap_or(0.0)).unwrap_or(0.0).sqrt();
    let share_short = credible_ns > 0.0 && (published.work as f64) > (share_ns as f64 / credible_ns).floor();
    let unsafe_now = share_short || reference.0.exceeded_by(&since.0, z).unwrap_or(false);
    let too_tight = samples.refusals_since > 0
        && (reference.1.exceeded_by(&since.1, z).unwrap_or(false)
            || since.0.exceeded_by(&reference.0, z).unwrap_or(false));
    if !(unsafe_now || too_tight) {
        return Some(published);
    }
    // If an unsafe budget can no longer fund one entry, propagate None.
    // Failed optional expansion alone need not retire a safe old budget.
    adopt(&mut samples, renewal).or_else(|| (!unsafe_now).then_some(published))
}

/// Start once during initialization, before the numerical allocation path.
pub(crate) fn start_observer() {
    #[cfg(target_os = "linux")]
    OBSERVER_START.call_once(|| {
        let mut counters = Counters::default();
        observe_resources(&mut counters);
        // If startup fails, the initial observation expires and routine work
        // defers. Authoritative processing and protection still proceed.
        let _ = std::thread::Builder::new()
            .name("host-resources".into())
            .spawn(move || {
                super::lower_priority();
                loop {
                    std::thread::sleep(OBSERVATION_INTERVAL);
                    observe_resources(&mut counters);
                }
            });
    });
}

// A native observation is current at each admission, but simultaneous
// reservations can still cover pages no thread has touched yet.
#[cfg(not(target_os = "linux"))]
#[derive(Default)]
struct NativeReservations {
    held: u64,
    ceiling: u64,
}

#[cfg(not(target_os = "linux"))]
fn native_reservations() -> std::sync::MutexGuard<'static, NativeReservations> {
    static LIVE: std::sync::Mutex<NativeReservations> =
        std::sync::Mutex::new(NativeReservations { held: 0, ceiling: 0 });
    LIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(not(target_os = "linux"))]
impl NativeReservations {
    fn room(&self, measured: u64) -> u64 {
        if self.held == 0 { measured } else { measured.min(self.ceiling.saturating_sub(self.held)) }
    }
}

/// Each outer solver retains its admissions until scope exit, including
/// across observations. Nested calls share the same reservation.
pub(crate) fn with_solver_memory<T>(compute: impl FnOnce() -> T) -> T {
    struct Reservation;
    impl Drop for Reservation {
        fn drop(&mut self) {
            if let Some((_, _, total)) = SOLVER_RESERVED.with(|slot| slot.take()) {
                // A table, prediction cache or decision may escape the
                // solver. End its scope charge but do not spend those
                // pages again before a fresh host reading.
                #[cfg(target_os = "linux")]
                { memory_window().live_bytes -= total; }
                #[cfg(not(target_os = "linux"))]
                { native_reservations().held -= total; }
            }
        }
    }
    let _reservation = SOLVER_RESERVED.with(|reserved| {
        if reserved.get().is_some() {
            None
        } else {
            reserved.set(Some((0, 0, 0)));
            Some(Reservation)
        }
    });
    compute()
}

/// A temporary may precede a retained output. Charge up to all of
/// the remaining bytes to the newest generation, since byte counts
/// alone cannot identify which pages were sampled.
pub(crate) fn release_solver_scratch(bytes: u64) {
    #[cfg(target_os = "linux")]
    SOLVER_RESERVED.with(|reserved| {
        let Some((generation, recent, total)) = reserved.get() else { return };
        let Some(left) = total.checked_sub(bytes) else { return };
        let mut window = memory_window();
        let remaining_recent = recent.min(left);
        window.live_bytes -= bytes;
        if generation == window.generation {
            window.solver_bytes -= recent - remaining_recent;
        }
        reserved.set(Some((generation, remaining_recent, left)));
    });
    #[cfg(not(target_os = "linux"))]
    SOLVER_RESERVED.with(|reserved| {
        let Some((_, _, total)) = reserved.get() else { return };
        let Some(left) = total.checked_sub(bytes) else { return };
        native_reservations().held -= bytes;
        reserved.set(Some((0, 0, left)));
    });
}

/// Check the estimated buffer against concurrent solver demand without host I/O.
pub(crate) fn check_solver_memory(additional_bytes: usize) -> mm_core::Result<()> {
    // A background solver stands still here while the event thread has a
    // backlog; the decision worker and the event thread pass straight on.
    super::background::yield_to_foreground();
    #[cfg(target_os = "linux")]
    {
        let requested = u64::try_from(additional_bytes)
            .map_err(|_| "inventory allocation size exceeds host address space")?;
        return SOLVER_RESERVED.with(|reserved| {
            let (generation, peak, total) = reserved.get().ok_or("Unknown: missing solver reservation")?;
            let mut window = memory_window();
            if let Some(cause) = limit_shortage(&window) {
                drop(window);
                super::background::note_stopped(cause);
                return Err(match cause {
                    Shortage::Unobserved => "Unknown: solver unavailable: the host resource observation is stale or unavailable",
                    Shortage::CpuQuota => "Unknown: solver unavailable: the cgroup CPU quota throttles the Trader",
                    _ => "Unknown: solver unavailable under memory pressure",
                }.into());
            }
            // Every admission since the last observation is summed: none of
            // them is in the measured headroom yet, and a solve that keeps
            // its buffers (condition segments, rows) holds all of them.
            // Charging only the largest let many small retained buffers
            // pass one by one until the host OOM-killed the Trader (Tokyo,
            // 2026-12-13 17:15, 1.6 GB anonymous RSS on the learning
            // thread). The next observation measures what is actually
            // live, freed temporaries included, and starts a new sum.
            let prior = if generation == window.generation { peak } else { 0 };
            let next = prior.checked_add(requested).ok_or("solver reservation size overflow")?;
            if requested >= window.solver_room().unwrap_or(0) {
                drop(window);
                super::background::note_stopped(Shortage::Memory);
                return Err("Unknown: solver buffer exceeds current memory headroom".into());
            }
            if window.live_bytes == 0 {
                window.live_ceiling = window.solver_headroom.unwrap_or(0);
            }
            // Admission bounds both totals by live_ceiling.
            window.live_bytes += requested;
            window.solver_bytes += requested;
            if let Some(pending) = &mut window.during_sample {
                *pending = pending.saturating_add(requested);
            }
            reserved.set(Some((window.generation, next, total + requested)));
            Ok(())
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let measured = measured_memory_headroom().ok_or("Unknown: no native memory reading")?;
        SOLVER_RESERVED.with(|reserved| {
            let (_, _, total) = reserved.get().ok_or("Unknown: missing solver reservation")?;
            let mut live = native_reservations();
            let requested = additional_bytes as u64;
            if requested >= live.room(measured) {
                return Err("Unknown: solver allocation lacks measured headroom".into());
            }
            if live.held == 0 { live.ceiling = measured; }
            live.held += requested;
            reserved.set(Some((0, 0, total + requested)));
            Ok(())
        })
    }
}

/// Why the host cannot take routine background work now, from what the
/// observer last read: no current reading, CPU the cgroup quota withheld,
/// or memory (a measured stall, an enforced boundary, or the solver
/// reservations at the measured headroom).
pub(super) fn host_shortage() -> Option<Shortage> {
    #[cfg(target_os = "linux")]
    {
        start_observer();
        limit_shortage(&memory_window())
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Which reading refuses any solver buffer now.
#[cfg(target_os = "linux")]
fn limit_shortage(window: &MemoryWindow) -> Option<Shortage> {
    if elapsed_ms() >= window.expires_ms || window.solver_headroom.is_none() {
        Some(Shortage::Unobserved)
    } else if CPU_THROTTLED.load(SeqCst) {
        Some(Shortage::CpuQuota)
    } else if window.solver_room().unwrap_or(0) == 0 {
        Some(Shortage::Memory)
    } else {
        None
    }
}

/// CPU over the last observation interval, in millionths of a core.
#[derive(Debug, Clone, Copy)]
pub(super) struct Cpu {
    /// `cpuN` lines of `/proc/stat`.
    pub cpus: u64,
    /// Steal jiffies over all jiffies of the aggregate `cpu` line.
    pub steal_ppm: u64,
    /// `utime + stime` of `/proc/self/stat`.
    pub process_ppm: u64,
    /// `utime + stime` of the learning thread's `/proc/self/task/<tid>/stat`.
    pub learning_ppm: u64,
    /// The cgroup CPU quota (`cpu.max`, the tightest level), when one is set.
    pub quota_ppm: Option<u64>,
}

/// `None` off Linux, before two samples, or while the observation is stale.
pub(super) fn cpu() -> Option<Cpu> {
    #[cfg(target_os = "linux")]
    {
        let cpus = CPUS.load(SeqCst);
        (cpus != 0 && elapsed_ms() < memory_window().expires_ms).then(|| Cpu {
            cpus,
            steal_ppm: STEAL_PPM.load(SeqCst),
            process_ppm: PROCESS_PPM.load(SeqCst),
            learning_ppm: LEARNING_PPM.load(SeqCst),
            quota_ppm: CPU_QUOTA_PPM.load(SeqCst).checked_sub(1),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// What the last observation read besides the CPU rates, each on its own:
/// memory, the cgroup CPU quota, I/O stalls.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Host {
    pub memory_headroom_bytes: Option<u64>,
    pub memory_pressured: bool,
    pub cpu_throttled: bool,
    /// `(some, full)` share of the last observation interval stalled on
    /// I/O (`/proc/pressure/io` totals), in millionths.
    pub io_stalled_ppm: Option<(u64, u64)>,
    pub stale: bool,
}

pub(super) fn host() -> Host {
    #[cfg(target_os = "linux")]
    {
        let window = memory_window();
        let stale = elapsed_ms() >= window.expires_ms || window.headroom.is_none();
        Host {
            memory_headroom_bytes: if stale { None } else { window.headroom },
            memory_pressured: window.pressured,
            cpu_throttled: CPU_THROTTLED.load(SeqCst),
            io_stalled_ppm: IO_SOME_PPM.load(SeqCst).checked_sub(1).zip(IO_FULL_PPM.load(SeqCst).checked_sub(1))
                .filter(|_| !stale),
            stale,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        Host::default()
    }
}

/// Per-index allowance from unreserved headroom, rounded down to a budget step.
pub(super) fn calibration_index_budget() -> u32 {
    const BYTES_PER_STEP: u64 = 64 * 1024;
    let per_index = unreserved_memory_headroom().unwrap_or(0) / 128;
    let rounded = (per_index / BYTES_PER_STEP) * BYTES_PER_STEP;
    rounded.min(u64::from(mm_core::engine::State::MAX_CALIBRATION_INDEX_BYTES)) as u32
}

/// The number of observations made; a status built at one is current
/// until the next.
pub(super) fn samples() -> u64 {
    #[cfg(target_os = "linux")]
    {
        SAMPLES.load(SeqCst)
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
    }
}

/// The calling thread is the learning thread: read its CPU time with the
/// process's.
pub(super) fn register_learning_thread() {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `gettid` takes no arguments and cannot fail.
        let tid = unsafe { libc::syscall(libc::SYS_gettid) };
        LEARNING_TID.store(u64::try_from(tid).unwrap_or(0), SeqCst);
    }
}

/// CPU time the learning thread has consumed, at the last observation.
pub(super) fn learning_thread_cpu_ns() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        LEARNING_CPU_NS.load(SeqCst).checked_sub(1)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg(target_os = "linux")]
fn elapsed_ms() -> u64 {
    super::background::elapsed_ns() / 1_000_000
}

/// The cumulative counters of the last observation, as the run log
/// reports them; `None` off Linux or before the first observation.
pub(crate) fn sample() -> Option<crate::runlog::ResourceSample> {
    #[cfg(target_os = "linux")]
    {
        start_observer();
        *CUMULATIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The largest resident size observed since the last call.
pub(crate) fn take_rss_window_peak() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        start_observer();
        Some(RSS_WINDOW_PEAK.swap(0, SeqCst)).filter(|&peak| peak != 0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

pub(crate) use mm_core::control::inventory::thread_cpu_ns;

/// What the observer keeps between samples.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct Counters {
    /// `nr_throttled` of each cgroup directory's `cpu.stat`, and the summed
    /// high/max/oom/oom_kill counts of each `memory.events` file read.
    throttled: BTreeMap<PathBuf, u64>,
    memory_events: BTreeMap<PathBuf, u64>,
    cpu: Option<CpuSample>,
    /// I/O stall totals (`some`, `full`, microseconds) at the last
    /// observation.
    io: Option<(u64, u64)>,
    /// When the last observation was made, and the event thread's time
    /// behind in all at it.
    observed: Option<(Instant, u64)>,
}

/// Cumulative CPU counters at one instant.
#[cfg(target_os = "linux")]
struct CpuSample {
    at: Instant,
    /// Jiffies of the aggregate `cpu` line: all states, and steal.
    host_total: u64,
    host_steal: u64,
    /// User and system CPU time of the process, and the clock ticks of the
    /// learning thread with its kernel thread id.
    process_ns: u64,
    learning: Option<(u64, u64)>,
}

/// `(cpus, all jiffies, steal jiffies, idle and I/O-wait jiffies)` from
/// `/proc/stat`. The aggregate line is `cpu user nice system idle iowait irq
/// softirq steal guest guest_nice`; guest time is already inside user and
/// nice.
#[cfg(target_os = "linux")]
fn host_cpu() -> Option<(u64, u64, u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let mut fields = text.lines().next()?.strip_prefix("cpu ")?.split_whitespace();
    let mut ticks = [0u64; 8];
    for tick in &mut ticks {
        *tick = fields.next()?.parse::<u64>().ok()?;
    }
    let total = ticks.iter().try_fold(0u64, |sum, tick| sum.checked_add(*tick))?;
    let cpus = text.lines()
        .filter(|line| line.strip_prefix("cpu").is_some_and(|rest| rest.starts_with(|c: char| c.is_ascii_digit())))
        .count();
    Some((u64::try_from(cpus).ok().filter(|&cpus| cpus != 0)?, total, ticks[7], ticks[3].saturating_add(ticks[4])))
}

/// User and system CPU time of this process, all threads.
#[cfg(target_os = "linux")]
fn process_cpu_ns() -> Option<u64> {
    // SAFETY: `getrusage` fills the whole record when it returns 0.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        (libc::getrusage(libc::RUSAGE_SELF, &mut usage) == 0).then_some(usage)
    }?;
    let ns = |time: libc::timeval| {
        u64::try_from(time.tv_sec).ok()?.checked_mul(1_000_000_000)?
            .checked_add(u64::try_from(time.tv_usec).ok()?.checked_mul(1_000)?)
    };
    ns(usage.ru_utime)?.checked_add(ns(usage.ru_stime)?)
}

/// `utime + stime` in clock ticks from a `stat` file of one of this
/// process's threads. The command name may contain spaces and parentheses;
/// the fields counted here follow its closing one (state is field 3,
/// `utime` 14, `stime` 15).
#[cfg(target_os = "linux")]
fn task_ticks(path: &str) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut fields = text.get(text.rfind(')')? + 1..)?.split_whitespace().skip(11);
    fields.next()?.parse::<u64>().ok()?.checked_add(fields.next()?.parse::<u64>().ok()?)
}

/// `(some, full)` `total=` stall times of a pressure file, microseconds.
/// The CPU file of the host has no meaningful `full` line on every kernel;
/// its `some` is what is read.
#[cfg(target_os = "linux")]
fn pressure_totals(path: &Path) -> Option<(u64, Option<u64>)> {
    let text = std::fs::read_to_string(path).ok()?;
    let total = |kind: &str| text.lines().find_map(|line| {
        let mut fields = line.split_whitespace();
        (fields.next()? == kind).then_some(())?;
        fields.find_map(|field| field.strip_prefix("total="))?.parse::<u64>().ok()
    });
    Some((total("some")?, total("full")))
}

/// Reads the host's CPU counters; returns the cumulative host and process
/// readings for the run log.
#[cfg(target_os = "linux")]
fn observe_cpu(previous: &mut Option<CpuSample>, cumulative: &mut crate::runlog::ResourceSample) {
    use crate::runlog::ResourceSample;
    let at = Instant::now();
    let host = host_cpu();
    let process_ns = process_cpu_ns();
    if let Some((_, total, steal, idle)) = host {
        cumulative.cpu_total_ticks = total;
        cumulative.cpu_steal_ticks = steal;
        cumulative.cpu_idle_ticks = idle;
        cumulative.sources |= ResourceSample::HOST_CPU;
    }
    if let Some(process_ns) = process_ns {
        cumulative.process_cpu_ns = process_ns;
        cumulative.sources |= ResourceSample::PROCESS_CPU;
    }
    let sample = host.zip(process_ns).map(|((cpus, host_total, host_steal, _), process_ns)| {
        let learning = Some(LEARNING_TID.load(SeqCst)).filter(|&tid| tid != 0).and_then(|tid| {
            Some((tid, task_ticks(&format!("/proc/self/task/{tid}/stat"))?))
        });
        (cpus, CpuSample { at, host_total, host_steal, process_ns, learning })
    });
    let Some((cpus, sample)) = sample else {
        // Without a reading nothing is claimed about the CPU.
        CPUS.store(0, SeqCst);
        *previous = None;
        return;
    };
    // SAFETY: `sysconf` reads a constant of the running kernel.
    let ticks_per_second = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).unwrap_or(0);
    let rates = previous.as_ref().and_then(|before| {
        let host = sample.host_total.checked_sub(before.host_total).filter(|&jiffies| jiffies != 0)?;
        let steal = sample.host_steal.checked_sub(before.host_steal)?;
        let interval_ns = u64::try_from(sample.at.duration_since(before.at).as_nanos()).ok().filter(|&ns| ns != 0)?;
        if ticks_per_second == 0 {
            return None;
        }
        let process = u128::from(sample.process_ns.checked_sub(before.process_ns)?) * 1_000_000 / u128::from(interval_ns);
        // The same thread in both samples; a thread first seen now has
        // consumed nothing that the earlier process reading did not hold.
        let learning = match (sample.learning, before.learning) {
            (Some((tid, now)), Some((before_tid, before))) if tid == before_tid => {
                u128::from(now.checked_sub(before)?) * 1_000_000_000 * 1_000_000
                    / (u128::from(ticks_per_second) * u128::from(interval_ns))
            }
            _ => 0,
        };
        let process = u64::try_from(process).ok()?;
        Some((steal.saturating_mul(1_000_000) / host, process, u64::try_from(learning).ok()?.min(process)))
    });
    if let Some((_, ticks)) = sample.learning && ticks_per_second != 0 {
        let cpu_ns = u128::from(ticks) * 1_000_000_000 / u128::from(ticks_per_second);
        LEARNING_CPU_NS.store(u64::try_from(cpu_ns).unwrap_or(u64::MAX - 1).saturating_add(1), SeqCst);
    }
    match rates {
        Some((steal, process, learning)) => {
            STEAL_PPM.store(steal, SeqCst);
            PROCESS_PPM.store(process, SeqCst);
            LEARNING_PPM.store(learning, SeqCst);
            CPUS.store(cpus, SeqCst);
        }
        None => CPUS.store(0, SeqCst),
    }
    *previous = Some(sample);
}

#[cfg(target_os = "linux")]
fn observe_resources(counters: &mut Counters) {
    use crate::runlog::ResourceSample;
    let observed_ms = elapsed_ms();
    let mut cumulative = ResourceSample::default();
    observe_cpu(&mut counters.cpu, &mut cumulative);
    let now = Instant::now();
    let (interval_ns, behind_before_ns) = counters.observed.map_or((0, 0), |(at, behind)| {
        (u64::try_from(now.duration_since(at).as_nanos()).unwrap_or(u64::MAX), behind)
    });
    counters.observed = Some((now, super::background::observe_interval(behind_before_ns, interval_ns)));
    if let Some((some, _)) = pressure_totals(Path::new("/proc/pressure/cpu")) {
        cumulative.psi_cpu_some_us = some;
        cumulative.sources |= ResourceSample::PSI_CPU;
    }
    let memory = pressure_totals(Path::new("/proc/pressure/memory"));
    if let Some((some, Some(full))) = memory {
        cumulative.psi_memory_some_us = some;
        cumulative.psi_memory_full_us = full;
        cumulative.sources |= ResourceSample::PSI_MEMORY;
    }
    let io = pressure_totals(Path::new("/proc/pressure/io"));
    let io_shares = match (io, counters.io) {
        (Some((some, Some(full))), Some((before_some, before_full))) if interval_ns != 0 => {
            let share = |now: u64, before: u64| {
                u64::try_from(u128::from(now.saturating_sub(before)) * 1_000 * 1_000_000 / u128::from(interval_ns))
                    .unwrap_or(1_000_000).min(1_000_000)
            };
            Some((share(some, before_some), share(full, before_full)))
        }
        _ => None,
    };
    if let Some((some, Some(full))) = io {
        cumulative.psi_io_some_us = some;
        cumulative.psi_io_full_us = full;
        cumulative.sources |= ResourceSample::PSI_IO;
        counters.io = Some((some, full));
    } else {
        counters.io = None;
    }
    let (some, full) = io_shares.map_or((0, 0), |(some, full)| (some + 1, full + 1));
    IO_SOME_PPM.store(some, SeqCst);
    IO_FULL_PPM.store(full, SeqCst);
    memory_window().during_sample = Some(0);
    let Cgroup { pressured, memory_visible, cpu_throttled, headroom: cgroup, cpu_quota_ppm } =
        cgroup_pressure(counters);
    if let Some(pages) = std::fs::read_to_string("/proc/self/statm").ok()
        .and_then(|statm| statm.split_whitespace().nth(1)?.parse::<u64>().ok())
        // SAFETY: `sysconf` reads a constant of the running kernel.
        && let Ok(page) = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
    {
        let rss = pages.saturating_mul(page);
        let previous = LAST_RSS.swap(rss, SeqCst);
        if previous != 0 {
            let admitted = memory_window().solver_bytes;
            UNADMITTED_GROWTH_PEAK.fetch_max(rss.saturating_sub(previous).saturating_sub(admitted), SeqCst);
        }
        cumulative.rss_bytes = rss;
        cumulative.unadmitted_growth_peak_bytes = UNADMITTED_GROWTH_PEAK.load(SeqCst);
        RSS_WINDOW_PEAK.fetch_max(rss, SeqCst);
        cumulative.sources |= ResourceSample::RSS;
    }
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok();
    let field = |name: &str| meminfo.as_deref().and_then(|text| {
        text.lines().find_map(|line| {
            let tail = line.strip_prefix(name)?.strip_prefix(':')?;
            tail.split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()?
                .checked_mul(1024)
        })
    });
    let host = field("MemAvailable");
    // Page cache MemAvailable counts but that cannot be reclaimed before
    // its I/O completes. Unread: the solver's share is not established.
    let unreclaimable_cache = field("Dirty").zip(field("Writeback")).map(|(dirty, writeback)| dirty.saturating_add(writeback));
    if let Some(available) = host {
        cumulative.memory_available_bytes = available;
        cumulative.unreclaimable_cache_bytes = unreclaimable_cache.unwrap_or(0);
        cumulative.sources |= ResourceSample::MEMORY_AVAILABLE;
    }
    let headroom = host.filter(|_| memory_visible)
        .map(|available| cgroup.map_or(available, |room| available.min(room)));
    let solver_headroom = headroom.zip(unreclaimable_cache).map(|(room, cache)| {
        room.saturating_sub(cache).saturating_sub(UNADMITTED_GROWTH_PEAK.load(SeqCst))
    });
    let expires_ms = observed_ms.saturating_add(
        u64::try_from((OBSERVATION_INTERVAL * MAXIMUM_MISSED_OBSERVATIONS).as_millis()).unwrap_or(u64::MAX),
    );
    CPU_THROTTLED.store(cpu_throttled, SeqCst);
    CPU_QUOTA_PPM.store(cpu_quota_ppm.map_or(0, |quota| quota.saturating_add(1)), SeqCst);
    {
        let mut window = memory_window();
        cumulative.samples = SAMPLES.fetch_add(1, SeqCst) + 1;
        *window = MemoryWindow {
            generation: cumulative.samples,
            headroom: if pressured { Some(0) } else { headroom },
            solver_headroom: if pressured { Some(0) } else { solver_headroom },
            pressured,
            solver_bytes: window.during_sample.unwrap_or(0),
            during_sample: None,
            live_bytes: window.live_bytes,
            live_ceiling: window.live_ceiling,
            expires_ms,
        };
    }
    *CUMULATIVE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cumulative);
}

/// What one observation reads of the cgroup hierarchy (`cgroup_pressure`).
#[cfg(target_os = "linux")]
struct Cgroup {
    /// The advertised memory hierarchy and its finite limits were readable.
    memory_visible: bool,
    /// An enforced boundary is reached, or some level's `memory.events`
    /// counted a boundary hit or an OOM since the last observation. A grown
    /// `full` stall total is not pressure: on Tokyo (2026-12-13) page-cache
    /// reclaim behind the WAL added a few milliseconds of host `full` stall
    /// every few minutes with 1.3 GB available and no cgroup event, and
    /// each such growth stopped the solve in progress, so no first value
    /// release could complete. A shortage of memory itself shows as the
    /// measured headroom each solver buffer is checked against.
    pressured: bool,
    /// `nr_throttled` of some level's `cpu.stat` grew.
    cpu_throttled: bool,
    /// The least memory left below any level's `memory.high`/`memory.max`.
    headroom: Option<u64>,
    /// The tightest level's CPU quota, `cpu.max` quota over period, in
    /// millionths of a core.
    cpu_quota_ppm: Option<u64>,
}

/// The cgroup hierarchy of this process.
#[cfg(target_os = "linux")]
fn cgroup_pressure(counters: &mut Counters) -> Cgroup {
    let mut headroom: Option<u64> = None;
    let mut cpu_quota_ppm: Option<u64> = None;
    let grew = |events: &mut BTreeMap<PathBuf, u64>, path: PathBuf, count: Option<u64>| -> bool {
        let Some(count) = count else {
            events.remove(&path);
            return false;
        };
        events.insert(path, count).is_some_and(|before| count > before)
    };
    let (directories, mut memory_visible) = cgroup_directories();
    let mut pressured = false;
    let mut throttled_now = false;
    for (directory, version) in &directories {
        let unified = *version == Hierarchy::Unified;
        let read = |name: &str| std::fs::read_to_string(directory.join(name));
        if *version != Hierarchy::Cpu {
            let boundaries: &[&str] = if unified {
                &["memory.high", "memory.max"]
            } else {
                &["memory.limit_in_bytes"]
            };
            let mut tightest = None::<u64>;
            for &name in boundaries {
                match read(name) {
                    Ok(text) if text.trim() == "max" && unified => {}
                    Ok(text) => match text.trim().parse::<u64>() {
                        Ok(limit) => tightest = Some(tightest.map_or(limit, |old| old.min(limit))),
                        Err(_) => memory_visible = false,
                    },
                    // The unified root and subtrees without a delegated
                    // memory controller have no local boundary files.
                    Err(error) if unified && error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => memory_visible = false,
                }
            }
            if let Some(limit) = tightest {
                let usage = if unified { "memory.current" } else { "memory.usage_in_bytes" };
                // The charged usage includes page cache. Inactive file pages
                // are what the kernel reclaims first at the boundary (the
                // working set is usage minus them), so they are room, not
                // use: counted as used, the WAL's own cache would read as a
                // shortage and stop solves and refuse ingress.
                let reclaimable = read("memory.stat").ok().and_then(|text| {
                    let key = if unified { "inactive_file" } else { "total_inactive_file" };
                    text.lines().find_map(|line| {
                        let mut fields = line.split_whitespace();
                        (fields.next()? == key).then(|| fields.next()?.parse::<u64>().ok()).flatten()
                    })
                });
                match (read(usage).ok().and_then(|s| s.trim().parse::<u64>().ok()), reclaimable) {
                    (Some(used), Some(reclaimable)) => {
                        let working = used.saturating_sub(reclaimable);
                        let available = limit.saturating_sub(working);
                        headroom = Some(headroom.map_or(available, |old| old.min(available)));
                        pressured |= working >= limit;
                    }
                    _ => memory_visible = false,
                }
            }
            let path = directory.join(if unified { "memory.events" } else { "memory.failcnt" });
            let events = std::fs::read_to_string(&path).ok().and_then(|text| {
                if !unified {
                    return text.trim().parse::<u64>().ok();
                }
                Some(text.lines().filter_map(|line| {
                    let mut fields = line.split_whitespace();
                    match fields.next()? {
                        "high" | "max" | "oom" | "oom_kill" => fields.next()?.parse::<u64>().ok(),
                        _ => None,
                    }
                }).fold(0u64, u64::saturating_add))
            });
            pressured |= grew(&mut counters.memory_events, path, events);
        }
        let quota_period = if unified {
            read("cpu.max").ok().and_then(|text| {
                let mut fields = text.split_whitespace();
                Some((fields.next()?.parse::<u64>().ok()?, fields.next()?.parse::<u64>().ok()?))
            })
        } else {
            // A v1 quota of -1 is unlimited.
            let micros = |name| read(name).ok()?.trim().parse::<u64>().ok();
            micros("cpu.cfs_quota_us").zip(micros("cpu.cfs_period_us"))
        };
        if let Some((quota, period)) = quota_period.filter(|&(_, period)| period != 0)
            && let Ok(ppm) = u64::try_from(u128::from(quota) * 1_000_000 / u128::from(period))
        {
            cpu_quota_ppm = Some(cpu_quota_ppm.map_or(ppm, |old| old.min(ppm)));
        }
        let path = directory.join("cpu.stat");
        if let Some(throttled) = std::fs::read_to_string(&path).ok().and_then(|text| {
            text.lines().find_map(|line| {
                let mut fields = line.split_whitespace();
                if fields.next()? != "nr_throttled" {
                    return None;
                }
                fields.next()?.parse::<u64>().ok()
            })
        }) {
            let previous = counters.throttled.insert(path, throttled);
            throttled_now |= previous.is_some_and(|previous| throttled > previous);
        }
    }
    // A cgroup move ends the old counters' scope and bounds these caches by
    // the current hierarchy, independent of the number of migrations.
    let current = |path: &PathBuf| path.parent().is_some_and(|parent| directories.contains_key(parent));
    counters.throttled.retain(|path, _| current(path));
    counters.memory_events.retain(|path, _| current(path));
    Cgroup { pressured, memory_visible, cpu_throttled: throttled_now, headroom, cpu_quota_ppm }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hierarchy {
    Unified,
    Memory,
    Cpu,
}

/// Match each controller to its own membership, including hybrid hosts.
/// Keep the widest visible ancestry across bind mounts. Missing access to
/// an advertised memory hierarchy cannot establish host-only headroom.
#[cfg(target_os = "linux")]
fn cgroup_directories() -> (BTreeMap<PathBuf, Hierarchy>, bool) {
    let mut directories = BTreeMap::new();
    let (Ok(members), Ok(mounts)) = (
        std::fs::read_to_string("/proc/self/cgroup"),
        std::fs::read_to_string("/proc/self/mountinfo"),
    ) else { return (directories, false); };
    let mut memory_visible = None;
    let mut unified_visible = None;
    for line in members.lines() {
        let mut fields = line.splitn(3, ':');
        let (Some(id), Some(controllers), Some(member)) = (fields.next(), fields.next(), fields.next())
            else { continue; };
        let version = if id == "0" && controllers.is_empty() {
            Hierarchy::Unified
        } else if controllers.split(',').any(|name| name == "memory") {
            Hierarchy::Memory
        } else if controllers.split(',').any(|name| name == "cpu") {
            Hierarchy::Cpu
        } else {
            continue;
        };
        let member = Path::new(member);
        let mut visible = false;
        for line in mounts.lines() {
            let Some((mount, filesystem)) = line.split_once(" - ") else { continue; };
            let mut fs = filesystem.split_whitespace();
            let Some(kind) = fs.next() else { continue; };
            let options = fs.nth(1).unwrap_or_default();
            if version == Hierarchy::Unified {
                if kind != "cgroup2" { continue; }
            } else if kind != "cgroup" || !controllers.split(',')
                .filter(|name| matches!(*name, "memory" | "cpu"))
                .all(|name| options.split(',').any(|option| option == name))
            {
                continue;
            }
            let mut fields = mount.split_whitespace().skip(3);
            let (Some(root), Some(point)) = (fields.next(), fields.next()) else { continue; };
            let root = mount_path(root);
            let point = mount_path(point);
            let Ok(relative) = member.strip_prefix(&root).or_else(|_| member.strip_prefix("/"))
                else { continue; };
            if relative.components().any(|part| !matches!(part, std::path::Component::Normal(_))) {
                continue;
            }
            let leaf = point.join(relative);
            if !leaf.is_dir() { continue; }
            visible = true;
            for path in leaf.ancestors().take_while(|path| path.starts_with(&point)) {
                directories.insert(path.to_path_buf(), version);
            }
        }
        match version {
            Hierarchy::Unified => unified_visible = Some(visible),
            Hierarchy::Memory => memory_visible = Some(visible),
            Hierarchy::Cpu => {}
        }
    }
    (directories, memory_visible.or(unified_visible).unwrap_or(true))
}

#[cfg(target_os = "linux")]
fn mount_path(field: &str) -> PathBuf {
    // mountinfo escapes whitespace and backslashes with three octal digits.
    PathBuf::from(field.replace("\\040", " ").replace("\\011", "\t")
        .replace("\\012", "\n").replace("\\134", "\\"))
}

#[cfg(test)]
mod queue_filter_budget_tests {
    use super::Moments;

    /// A deterministic AR(1) series about 100: x_t = 100 + d_t,
    /// d_t = φ d_{t−1} + ε_t, ε the sum of twelve LCG uniforms less six.
    fn ar(phi: f64, n: usize) -> Vec<f64> {
        let (mut state, mut deviation) = (12345u64, 0.0);
        (0..n).map(|_| {
            let mut sum = 0.0;
            for _ in 0..12 {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                sum += (state >> 11) as f64 / (1u64 << 53) as f64;
            }
            deviation = phi * deviation + (sum - 6.0);
            100.0 + deviation
        }).collect()
    }

    fn batch(values: &[f64]) -> Moments {
        let mut moments = Moments::EMPTY;
        values.iter().for_each(|value| moments.push(*value));
        moments
    }

    /// Stationary series, independent or strongly autocorrelated: a growing
    /// batch after a reference of 200 is found significantly above it no
    /// more often than the one-sided level of z (0.005 at z = 2.576).
    #[test]
    fn autocorrelated_stationary_batches_rarely_exceed_the_reference() {
        let z = 2.576;
        for phi in [0.0, 0.9, 0.99] {
            let series = ar(phi, 20_000);
            let (mut checks, mut exceeded) = (0u32, 0u32);
            for start in (0..19_000).step_by(500) {
                let reference = batch(&series[start..start + 200]);
                let mut later = Moments::EMPTY;
                for value in &series[start + 200..start + 1000] {
                    later.push(*value);
                    if let Some(found) = reference.exceeded_by(&later, z) {
                        checks += 1;
                        exceeded += u32::from(found);
                    }
                }
            }
            assert!(f64::from(exceeded) <= 0.005 * f64::from(checks), "phi {phi}: {exceeded} of {checks}");
        }
    }

    #[test]
    fn a_risen_mean_exceeds_and_merging_keeps_the_moments() {
        let z = 2.576;
        let series = ar(0.0, 100);
        let reference = batch(&series[..50]);
        let risen: Vec<f64> = series[50..].iter().map(|value| value + 10.0).collect();
        assert_eq!(reference.exceeded_by(&batch(&risen), z), Some(true));
        assert_eq!(batch(&risen).exceeded_by(&reference, z), Some(false));
        assert_eq!(reference.exceeded_by(&batch(&risen[..2]), z), None);
        let series = ar(0.9, 16);
        let (merged, whole) = (batch(&series[..7]).merged(&batch(&series[7..])), batch(&series));
        assert_eq!(merged.n, whole.n);
        assert!((merged.mean() - whole.mean()).abs() < 1e-9);
        assert!((merged.autocorrelation().unwrap() - whole.autocorrelation().unwrap()).abs() < 1e-9);
        assert_eq!(merged.min, whole.min);
    }

    /// A series without spread still tests (standard error 0): a host whose
    /// measurement never moves must not freeze the budget.
    #[test]
    fn constant_series_still_test() {
        let z = 2.576;
        let (flat, higher) = (batch(&[100.0; 5]), batch(&[101.0; 5]));
        assert_eq!(flat.exceeded_by(&higher, z), Some(true));
        assert_eq!(flat.exceeded_by(&batch(&[100.0; 5]), z), Some(false));
        assert_eq!(flat.mean_variance(flat.autocorrelation().unwrap_or(0.0)), Some(0.0));
    }
}
