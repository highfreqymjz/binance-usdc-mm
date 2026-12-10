//! Placement of the Trader's threads on the host's CPUs (final closeout §7).
//!
//! The operating system schedules every thread; nothing here schedules
//! work. What is decided once, from the target machine itself, is whether
//! the event thread gets a physical core of its own:
//!
//! * the CPUs the process may run on (`sched_getaffinity`, which already
//!   reflects a cpuset cgroup or `taskset` the operator set);
//! * the physical cores they form (`/sys/devices/system/cpu/cpuN/topology`:
//!   package and core id; SMT siblings share a core);
//! * how much interrupt work each CPU carries (`/proc/interrupts`, the sum
//!   of every source's count on that CPU since boot).
//!
//! With at least two whole physical cores allowed, the event thread is
//! pinned to the first hardware thread of the core whose hardware threads
//! carry the fewest interrupts (ties: the lowest CPU number among them), the
//! other hardware threads of that core are left idle, and every other
//! thread (network, command, writers, learning) runs on the remaining
//! allowed CPUs, where the background threads also stay at nice 19 or the
//! idle class. With fewer, nothing is pinned: a single core shared by the
//! event thread and the rest is the operating system's to schedule, and
//! reserving it would only take time from the threads the event thread
//! waits on. Where the topology cannot be read the same holds. No CPU is
//! named in the source.

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// Why the decision came out as it did; reported in the background status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlacementReason {
    /// Pinned: at least two whole physical cores were allowed.
    EventCoreReserved,
    /// Fewer than two whole physical cores are allowed.
    TooFewPhysicalCores,
    /// The allowed set or the topology could not be read.
    TopologyUnreadable,
    /// Not a Linux target: the operating system places every thread.
    Unsupported,
    /// The event thread could not be pinned (`sched_setaffinity` refused).
    PinRefused,
}

/// The placement in force, plain values only (copied by the event thread
/// into the background status without allocating).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Placement {
    pub reason: PlacementReason,
    /// Allowed hardware threads and the whole physical cores they form.
    pub allowed_cpus: u32,
    pub physical_cores: u32,
    /// The event thread's CPU when pinned.
    pub event_cpu: Option<u32>,
    /// Hardware threads left idle beside it (its SMT siblings).
    pub idle_siblings: u32,
    /// Hardware threads every other thread runs on when pinned.
    pub other_cpus: u32,
}

impl Placement {
    fn unpinned(reason: PlacementReason, allowed_cpus: u32, physical_cores: u32) -> Self {
        Self { reason, allowed_cpus, physical_cores, event_cpu: None, idle_siblings: 0, other_cpus: allowed_cpus }
    }
}

/// One physical core: its allowed hardware threads, ascending.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct Core {
    package: u32,
    core: u32,
    threads: Vec<u32>,
    /// Hardware threads of the core outside the allowed set: a core with
    /// any is not whole and is never reserved.
    outside: usize,
}

#[cfg(any(target_os = "linux", test))]
/// The decision from read values, a pure function: `allowed` CPU numbers,
/// `topology(cpu)` = (package, core id, siblings), `interrupts(cpu)`.
fn decide(
    allowed: &[u32],
    topology: &dyn Fn(u32) -> Option<(u32, u32, Vec<u32>)>,
    interrupts: &dyn Fn(u32) -> u64,
) -> (Placement, Option<(u32, Vec<u32>)>) {
    let count = allowed.len() as u32;
    let mut cores: Vec<Core> = Vec::new();
    for &cpu in allowed {
        let Some((package, core, siblings)) = topology(cpu) else {
            return (Placement::unpinned(PlacementReason::TopologyUnreadable, count, 0), None);
        };
        match cores.iter_mut().find(|known| known.package == package && known.core == core) {
            Some(known) => known.threads.push(cpu),
            None => cores.push(Core {
                package, core, threads: vec![cpu],
                outside: siblings.iter().filter(|sibling| !allowed.contains(sibling)).count(),
            }),
        }
    }
    for core in &mut cores {
        core.threads.sort_unstable();
    }
    let whole: Vec<&Core> = cores.iter().filter(|core| core.outside == 0).collect();
    let physical = whole.len() as u32;
    if whole.len() < 2 {
        return (Placement::unpinned(PlacementReason::TooFewPhysicalCores, count, physical), None);
    }
    let load = |core: &Core| core.threads.iter().map(|&cpu| interrupts(cpu)).fold(0u64, u64::saturating_add);
    let chosen = whole.iter().min_by(|a, b| load(a).cmp(&load(b)).then(a.threads[0].cmp(&b.threads[0])))
        .expect("at least two whole cores");
    let event = chosen.threads[0];
    let others: Vec<u32> = allowed.iter().copied().filter(|cpu| !chosen.threads.contains(cpu)).collect();
    let placement = Placement {
        reason: PlacementReason::EventCoreReserved,
        allowed_cpus: count,
        physical_cores: physical,
        event_cpu: Some(event),
        idle_siblings: (chosen.threads.len() - 1) as u32,
        other_cpus: others.len() as u32,
    };
    (placement, Some((event, others)))
}

/// The plan: the reported placement and, when pinned, the event CPU and
/// the CPUs every other thread runs on.
struct Plan {
    placement: Placement,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    sets: Option<(u32, Vec<u32>)>,
}

static PLAN: OnceLock<Plan> = OnceLock::new();
static PIN_REFUSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "linux")]
mod host {
    use std::collections::BTreeMap;

    pub(super) fn allowed() -> Option<Vec<u32>> {
        // SAFETY: a zeroed cpu_set_t is the empty set; the call fills it for
        // the calling thread.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
                return None;
            }
            let cpus: Vec<u32> = (0..libc::CPU_SETSIZE as usize)
                .filter(|&cpu| libc::CPU_ISSET(cpu, &set)).map(|cpu| cpu as u32).collect();
            (!cpus.is_empty()).then_some(cpus)
        }
    }

    fn read_u32(path: &str) -> Option<u32> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }

    /// A kernel CPU list such as `0-3,8,10-11`.
    pub(super) fn parse_list(text: &str) -> Option<Vec<u32>> {
        let mut out = Vec::new();
        for part in text.trim().split(',').filter(|part| !part.is_empty()) {
            match part.split_once('-') {
                Some((low, high)) => {
                    let (low, high): (u32, u32) = (low.parse().ok()?, high.parse().ok()?);
                    if low > high {
                        return None;
                    }
                    out.extend(low..=high);
                }
                None => out.push(part.parse().ok()?),
            }
        }
        Some(out)
    }

    pub(super) fn topology(cpu: u32) -> Option<(u32, u32, Vec<u32>)> {
        let base = format!("/sys/devices/system/cpu/cpu{cpu}/topology");
        let package = read_u32(&format!("{base}/physical_package_id"))?;
        let core = read_u32(&format!("{base}/core_id"))?;
        let siblings = std::fs::read_to_string(format!("{base}/core_cpus_list"))
            .or_else(|_| std::fs::read_to_string(format!("{base}/thread_siblings_list"))).ok()
            .and_then(|text| parse_list(&text))?;
        Some((package, core, siblings))
    }

    /// Interrupts per CPU since boot: the header names the CPU columns.
    pub(super) fn interrupts() -> BTreeMap<u32, u64> {
        let Ok(text) = std::fs::read_to_string("/proc/interrupts") else { return BTreeMap::new() };
        parse_interrupts(&text)
    }

    pub(super) fn parse_interrupts(text: &str) -> BTreeMap<u32, u64> {
        let mut lines = text.lines();
        let Some(header) = lines.next() else { return BTreeMap::new() };
        let columns: Vec<u32> = header.split_whitespace()
            .filter_map(|name| name.strip_prefix("CPU")?.parse().ok()).collect();
        let mut totals: BTreeMap<u32, u64> = columns.iter().map(|&cpu| (cpu, 0)).collect();
        for line in lines {
            let Some((_, counts)) = line.split_once(':') else { continue };
            for (cpu, field) in columns.iter().zip(counts.split_whitespace()) {
                let Ok(count) = field.parse::<u64>() else { break };
                if let Some(total) = totals.get_mut(cpu) {
                    *total = total.saturating_add(count);
                }
            }
        }
        totals
    }

    pub(super) fn set_affinity(cpus: &[u32]) -> bool {
        // SAFETY: the set is built from CPU numbers below CPU_SETSIZE and
        // applied to the calling thread only.
        unsafe {
            let mut set: libc::cpu_set_t = std::mem::zeroed();
            for &cpu in cpus {
                if (cpu as usize) < libc::CPU_SETSIZE as usize {
                    libc::CPU_SET(cpu as usize, &mut set);
                }
            }
            libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
        }
    }
}

fn plan() -> &'static Plan {
    PLAN.get_or_init(|| {
        #[cfg(target_os = "linux")]
        {
            let Some(allowed) = host::allowed() else {
                return Plan { placement: Placement::unpinned(PlacementReason::TopologyUnreadable, 0, 0), sets: None };
            };
            let interrupts = host::interrupts();
            let (placement, sets) = decide(&allowed, &host::topology, &|cpu| interrupts.get(&cpu).copied().unwrap_or(0));
            Plan { placement, sets }
        }
        #[cfg(not(target_os = "linux"))]
        {
            Plan { placement: Placement::unpinned(PlacementReason::Unsupported, 0, 0), sets: None }
        }
    })
}

/// Called by the Trader thread before it spawns any other: decides the
/// placement and moves the calling thread off the event core, so every
/// thread it spawns inherits the other CPUs.
pub(crate) fn begin() {
    #[cfg(target_os = "linux")]
    if let Some((_, others)) = &plan().sets {
        host::set_affinity(others);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = plan();
}

/// Called by the event thread as its loop starts: pins it to the event CPU.
pub(crate) fn enter_event_thread() {
    #[cfg(target_os = "linux")]
    if let Some((event, _)) = &plan().sets
        && !host::set_affinity(&[*event])
    {
        PIN_REFUSED.store(true, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Called first by every thread the event thread spawns: such a thread
/// would inherit the event CPU; it runs on the other CPUs instead.
pub(crate) fn leave_event_core() {
    #[cfg(target_os = "linux")]
    if let Some((_, others)) = &plan().sets {
        host::set_affinity(others);
    }
}

/// The placement in force, for the background status.
pub(crate) fn current() -> Placement {
    let placement = plan().placement;
    if PIN_REFUSED.load(std::sync::atomic::Ordering::SeqCst) {
        return Placement::unpinned(PlacementReason::PinRefused, placement.allowed_cpus, placement.physical_cores);
    }
    placement
}

#[cfg(test)]
mod tests {
    use super::*;

    fn smt(cpus: u32) -> impl Fn(u32) -> Option<(u32, u32, Vec<u32>)> {
        // Linux numbering of a two-way SMT package: cpu c and c + n/2 share
        // core c mod n/2.
        move |cpu| {
            let half = cpus / 2;
            let core = cpu % half;
            Some((0, core, vec![core, core + half]))
        }
    }

    #[test]
    fn two_whole_smt_cores_reserve_the_quietest_and_idle_its_sibling() {
        let allowed = [0, 1, 2, 3];
        let interrupts = |cpu: u32| [900, 10, 800, 20][cpu as usize];
        let (placement, sets) = decide(&allowed, &smt(4), &interrupts);
        // Core 1 = {1, 3} carries 30 interrupts against core 0's 1700.
        assert_eq!(placement.reason, PlacementReason::EventCoreReserved);
        assert_eq!(placement.event_cpu, Some(1));
        assert_eq!(placement.idle_siblings, 1);
        assert_eq!(sets, Some((1, vec![0, 2])));
    }

    #[test]
    fn one_physical_core_or_a_partial_core_is_left_to_the_scheduler() {
        let (placement, sets) = decide(&[0, 2], &smt(4), &|_| 0);
        assert_eq!(placement.reason, PlacementReason::TooFewPhysicalCores);
        assert!(sets.is_none());
        // Core 0 whole, core 1 only half allowed: one whole core.
        let (placement, _) = decide(&[0, 2, 1], &smt(4), &|_| 0);
        assert_eq!(placement.physical_cores, 1);
        assert_eq!(placement.reason, PlacementReason::TooFewPhysicalCores);
    }

    #[test]
    fn an_unreadable_topology_pins_nothing() {
        let (placement, sets) = decide(&[0, 1, 2], &|_| None, &|_| 0);
        assert_eq!(placement.reason, PlacementReason::TopologyUnreadable);
        assert!(sets.is_none());
    }

    #[test]
    fn ties_take_the_lowest_cpu_without_naming_one() {
        let single = |cpu: u32| Some((0, cpu, vec![cpu]));
        let (placement, sets) = decide(&[4, 6, 5], &single, &|_| 7);
        assert_eq!(placement.event_cpu, Some(4));
        assert_eq!(sets, Some((4, vec![6, 5])));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn kernel_lists_and_interrupt_columns_parse() {
        assert_eq!(host::parse_list("0-2,8,10-11\n"), Some(vec![0, 1, 2, 8, 10, 11]));
        let text = "           CPU0       CPU1\n  0:         40          2   IO-APIC   2-edge      timer\nNMI:          1          3   Non-maskable interrupts\nERR:          0\n";
        let totals = host::parse_interrupts(text);
        assert_eq!(totals.get(&0), Some(&41));
        assert_eq!(totals.get(&1), Some(&5));
    }
}
