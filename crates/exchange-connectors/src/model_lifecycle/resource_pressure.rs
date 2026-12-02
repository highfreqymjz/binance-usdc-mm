//! Admission for rebuildable numerical work using the running host's limits.
//! Required evidence persistence and incremental WAL consumption bypass this gate.

#[cfg(target_os = "linux")]
use std::{
    cell::Cell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{
        LazyLock, Once,
        atomic::{AtomicU64, Ordering::SeqCst},
    },
    time::Instant,
};

pub(super) const OBSERVATION_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);
#[cfg(target_os = "linux")]
const MAXIMUM_OBSERVATION_AGE_MS: u64 = 1_000;

#[cfg(target_os = "linux")]
static OBSERVER_START: Once = Once::new();
#[cfg(target_os = "linux")]
static ORIGIN: LazyLock<Instant> = LazyLock::new(Instant::now);
// A monotone debit allows a new observation to account for allocations
// admitted while its host files were being read.
#[cfg(target_os = "linux")]
static RESERVED_TOTAL: AtomicU64 = AtomicU64::new(0);
/// Measured headroom at the latest sample (0 under memory pressure).
#[cfg(target_os = "linux")]
static HEADROOM: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static RESERVED_ACTIVE: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static RESERVATION_LIMIT: AtomicU64 = AtomicU64::new(0);
#[cfg(target_os = "linux")]
static OBSERVATION_EXPIRES_MS: AtomicU64 = AtomicU64::new(0);

#[cfg(target_os = "linux")]
thread_local! {
    static SOLVER_RESERVED: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Start once during initialization, before the numerical allocation path.
pub(crate) fn start_observer() {
    #[cfg(target_os = "linux")]
    OBSERVER_START.call_once(|| {
        let mut counters = BTreeMap::new();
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

/// Collect a solver's estimated bytes for the duration of its computation.
/// Nested computation uses the same reservation. Returning a result only
/// releases the active debit. The total is credited by the next host sample,
/// which also observes publications retained by readers.
pub(crate) fn with_solver_memory<T>(compute: impl FnOnce() -> T) -> T {
    #[cfg(target_os = "linux")]
    {
        struct Reservation;
        impl Drop for Reservation {
            fn drop(&mut self) {
                let bytes = SOLVER_RESERVED.with(|reserved| reserved.replace(None).unwrap_or(0));
                RESERVED_ACTIVE.fetch_sub(bytes, SeqCst);
            }
        }
        let _reservation = SOLVER_RESERVED.with(|reserved| {
            if reserved.get().is_some() {
                None
            } else {
                reserved.set(Some(0));
                Some(Reservation)
            }
        });
        compute()
    }
    #[cfg(not(target_os = "linux"))]
    compute()
}

/// Reserve estimated buffer bytes without reading host files or taking a lock.
pub(crate) fn check_solver_memory(additional_bytes: usize) -> mm_core::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let requested = u64::try_from(additional_bytes)
            .map_err(|_| "inventory allocation size exceeds host address space")?;
        return SOLVER_RESERVED.with(|reserved| {
            let next = reserved
                .get()
                .and_then(|bytes| bytes.checked_add(requested))
                .ok_or("Unknown: missing solver reservation or allocation size overflow")?;
            current_limit().ok_or(
                "Unknown: solver unavailable under host resource pressure or stale observation",
            )?;
            if requested == 0 {
                // A zero-byte probe asks whether any headroom remains now.
                return (HEADROOM.load(SeqCst) > 0)
                    .then_some(())
                    .ok_or_else(|| "Unknown: solver buffer exceeds current memory headroom".into());
            }
            // The sample reads cumulative reservations before active ones.
            // Publish this active reservation before charging the total.
            RESERVED_ACTIVE
                .try_update(SeqCst, SeqCst, |bytes| bytes.checked_add(requested))
                .map_err(|_| "solver reservation size overflow")?;
            // Each request must fit the measured headroom. The estimates are
            // of temporary buffers that the solve frees as it runs: charging
            // their sum refused 570 KB requests at an 870 MiB debit while the
            // Learner's cgroup peak was 148 MiB with no high/max/OOM events.
            // Memory stalls and enforced boundaries still refuse (headroom 0),
            // and the cgroup maximum confines any overrun to the Learner.
            if requested >= HEADROOM.load(SeqCst) {
                RESERVED_ACTIVE.fetch_sub(requested, SeqCst);
                return Err("Unknown: solver buffer exceeds current memory headroom".into());
            }
            RESERVED_TOTAL.fetch_add(requested, SeqCst);
            reserved.set(Some(next));
            Ok(())
        });
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = additional_bytes;
        Ok(())
    }
}

/// Defer routine refinement while measured memory stalls, an enforced memory
/// boundary, or new CPU throttling competes with authoritative processing.
pub(super) fn routine_work_should_wait() -> bool {
    #[cfg(target_os = "linux")]
    {
        start_observer();
        current_limit().is_none_or(|limit| RESERVED_TOTAL.load(SeqCst) >= limit)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
fn current_limit() -> Option<u64> {
    if elapsed_ms() >= OBSERVATION_EXPIRES_MS.load(SeqCst) {
        return None;
    }
    let limit = RESERVATION_LIMIT.load(SeqCst);
    (limit != 0).then_some(limit)
}

#[cfg(target_os = "linux")]
fn elapsed_ms() -> u64 {
    u64::try_from(ORIGIN.elapsed().as_millis()).unwrap_or(u64::MAX)
}

#[cfg(target_os = "linux")]
fn observe_resources(counters: &mut BTreeMap<PathBuf, u64>) {
    let observed_ms = elapsed_ms();
    let total = RESERVED_TOTAL.load(SeqCst);
    let (cgroup_pressured, cgroup) = cgroup_pressure(counters);
    let pressured = cgroup_pressured | hypervisor_throttled();
    let host = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| {
            text.lines().find_map(|line| {
                let tail = line.strip_prefix("MemAvailable:")?;
                tail.split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()?
                    .checked_mul(1024)
            })
        });
    let limit = if pressured {
        0
    } else {
        host.into_iter().chain(cgroup).min().map_or(0, |headroom| {
            total.saturating_add(headroom)
        })
    };
    HEADROOM.store(if pressured { 0 } else {
        host.into_iter().chain(cgroup).min().unwrap_or(0)
    }, SeqCst);
    RESERVATION_LIMIT.store(limit, SeqCst);
    OBSERVATION_EXPIRES_MS.store(
        observed_ms.saturating_add(MAXIMUM_OBSERVATION_AGE_MS),
        SeqCst,
    );
}

#[cfg(target_os = "linux")]
fn cgroup_pressure(counters: &mut BTreeMap<PathBuf, u64>) -> (bool, Option<u64>) {
    let mut headroom: Option<u64> = None;
    let mut pressured = memory_stalled(Path::new("/proc/pressure/memory"));
    let directories = cgroup_directories();
    for directory in &directories {
        let current = std::fs::read_to_string(directory.join("memory.current"))
            .ok().and_then(|text| text.trim().parse::<u64>().ok());
        for boundary in ["memory.high", "memory.max"] {
            let limit = std::fs::read_to_string(directory.join(boundary))
                .ok().and_then(|text| text.trim().parse::<u64>().ok());
            if let (Some(used), Some(limit)) = (current, limit) {
                let available = limit.saturating_sub(used);
                headroom = Some(headroom.map_or(available, |previous| previous.min(available)));
                pressured |= used >= limit;
            }
        }
        pressured |= memory_stalled(&directory.join("memory.pressure"));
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
            let previous = counters.insert(path, throttled);
            pressured |= previous.is_some_and(|previous| throttled > previous);
        }
    }
    // A cgroup move ends the old counters' scope and bounds this cache by
    // the current hierarchy, independent of the number of migrations.
    counters.retain(|path, _| path.parent().is_some_and(|parent| directories.iter().any(|directory| directory == parent)));
    (pressured, headroom)
}

/// CPU throttling one level up: the hypervisor withheld CPU from this
/// virtual machine (`steal` in /proc/stat) since the adjacent observation, as
/// a burstable host does once its CPU credit is spent. Deferring routine
/// refinement then lets the host earn credit back for the event thread and
/// the live decision.
#[cfg(target_os = "linux")]
fn hypervisor_throttled() -> bool {
    static LAST_STEAL: AtomicU64 = AtomicU64::new(u64::MAX);
    let Some(steal) = std::fs::read_to_string("/proc/stat").ok().and_then(|text| {
        let line = text.lines().find(|line| line.starts_with("cpu "))?;
        line.split_whitespace().nth(8)?.parse::<u64>().ok()
    }) else { return false };
    let previous = LAST_STEAL.swap(steal, SeqCst);
    previous != u64::MAX && steal > previous
}

#[cfg(target_os = "linux")]
fn memory_stalled(path: &Path) -> bool {
    std::fs::read_to_string(path).is_ok_and(|text| {
        text.lines().any(|line| {
            let mut fields = line.split_whitespace();
            fields.next() == Some("full") && fields.any(|field| {
                field.strip_prefix("avg10=").and_then(|value| value.parse::<f64>().ok())
                    .is_some_and(|value| value > 0.0)
            })
        })
    })
}

/// Honor ancestor limits as well as the process's leaf. Mount roots can differ
/// from the namespace-relative membership returned by /proc/self/cgroup.
#[cfg(target_os = "linux")]
fn cgroup_directories() -> Vec<PathBuf> {
    let Some(member) = std::fs::read_to_string("/proc/self/cgroup").ok()
        .and_then(|text| text.lines().find_map(|line| line.strip_prefix("0::").map(str::to_owned)))
    else { return Vec::new(); };
    let Ok(mounts) = std::fs::read_to_string("/proc/self/mountinfo") else { return Vec::new(); };
    for line in mounts.lines() {
        let Some((mount, filesystem)) = line.split_once(" - ") else { continue; };
        if filesystem.split_whitespace().next() != Some("cgroup2") { continue; }
        let fields = mount.split_whitespace().collect::<Vec<_>>();
        let (Some(root), Some(point)) = (fields.get(3), fields.get(4)) else { continue; };
        let root = mount_path(root);
        let point = mount_path(point);
        let member = Path::new(&member);
        let relative = member.strip_prefix(&root).or_else(|_| member.strip_prefix("/"));
        let Ok(relative) = relative else { continue; };
        if relative.components().any(|part| !matches!(part, std::path::Component::Normal(_))) {
            continue;
        }
        let leaf = point.join(relative);
        if !leaf.is_dir() { continue; }
        return leaf.ancestors().take_while(|path| path.starts_with(&point))
            .map(Path::to_path_buf).collect();
    }
    Vec::new()
}

#[cfg(target_os = "linux")]
fn mount_path(field: &str) -> PathBuf {
    // mountinfo escapes whitespace and backslashes with three octal digits.
    PathBuf::from(field.replace("\\040", " ").replace("\\011", "\t")
        .replace("\\012", "\n").replace("\\134", "\\"))
}
