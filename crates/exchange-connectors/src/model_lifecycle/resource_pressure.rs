//! Admission for rebuildable numerical work using the running host's limits.
//! Required evidence persistence and incremental WAL consumption bypass this gate.

#[cfg(target_os = "linux")]
use std::{collections::BTreeMap, path::{Path, PathBuf}, sync::{LazyLock, Mutex}};

#[cfg(target_os = "linux")]
static PRESSURE_COUNTERS: LazyLock<Mutex<BTreeMap<PathBuf, u64>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Recheck headroom before solver allocation stages. Current usage includes
/// the previous publication, retained candidates and concurrent process memory.
pub(super) fn check_solver_memory(additional_bytes: usize) -> mm_core::Result<()> {
    #[cfg(target_os = "linux")]
    {
        if routine_work_should_wait() {
            return Err("inventory refinement deferred: host resource pressure".into());
        }
        let requested = u64::try_from(additional_bytes)
            .map_err(|_| "inventory allocation size exceeds host address space")?;
        let mut headroom = None;
        if let Ok(text) = std::fs::read_to_string("/proc/meminfo") {
            headroom = text.lines().find_map(|line| {
                let tail = line.strip_prefix("MemAvailable:")?;
                tail.split_whitespace().next()?.parse::<u64>().ok()?.checked_mul(1024)
            });
        }
        for directory in cgroup_directories() {
            let current = std::fs::read_to_string(directory.join("memory.current"))
                .ok().and_then(|text| text.trim().parse::<u64>().ok());
            let Some(current) = current else { continue; };
            for boundary in ["memory.high", "memory.max"] {
                let limit = std::fs::read_to_string(directory.join(boundary))
                    .ok().and_then(|text| text.trim().parse::<u64>().ok());
                if let Some(limit) = limit {
                    let available = limit.saturating_sub(current);
                    headroom = Some(headroom.map_or(available, |previous| previous.min(available)));
                }
            }
        }
        if headroom.is_some_and(|available| requested >= available) {
            return Err("inventory refinement deferred: solver buffer exceeds current memory headroom".into());
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = additional_bytes;
    Ok(())
}

/// Defer routine refinement while measured memory stalls, an enforced memory
/// boundary, or new CPU throttling competes with authoritative processing.
pub(super) fn routine_work_should_wait() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut pressured = memory_stalled(Path::new("/proc/pressure/memory"));
        let Ok(mut counters) = PRESSURE_COUNTERS.lock() else { return true; };
        let directories = cgroup_directories();
        for directory in &directories {
            let current = std::fs::read_to_string(directory.join("memory.current"))
                .ok().and_then(|text| text.trim().parse::<u64>().ok());
            for boundary in ["memory.high", "memory.max"] {
                let limit = std::fs::read_to_string(directory.join(boundary))
                    .ok().and_then(|text| text.trim().parse::<u64>().ok());
                pressured |= matches!((current, limit), (Some(used), Some(limit)) if used >= limit);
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
        pressured
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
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
