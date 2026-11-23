//! Where a release build spends its memory and time, stage by stage.
//!
//! The build process switches the record on (`start`); every other process
//! leaves it off and each call here is then one atomic load. A stage is a
//! stretch of the build between two `enter` calls, in the order they run: a
//! stage that runs twice is listed twice. Each stage reports, when it ends,
//! its duration, the resident memory at its end, the highest resident
//! memory sampled inside it, the process's high-water mark, and the counts
//! (modes, actions, transitions, …) the stage declared. The same lines go to
//! the standard error as they happen, so a process the kernel ends leaves
//! the stage it died in, and how far its memory had grown, in what the
//! parent reports.
//!
//! Nothing here changes what is built.
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

/// One finished stage.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageRecord {
    pub stage: String,
    pub seconds: f64,
    /// Resident memory when the stage ended.
    pub rss_bytes: u64,
    /// Highest resident memory sampled while the stage ran (its start and
    /// end included).
    pub stage_peak_rss_bytes: u64,
    /// The operating system's high-water mark of the process at the stage's
    /// end.
    pub process_peak_rss_bytes: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counts: BTreeMap<String, u64>,
}

struct Open {
    stage: &'static str,
    since: Instant,
    counts: BTreeMap<String, u64>,
}
#[derive(Default)]
struct Recorder {
    open: Option<Open>,
    done: Vec<StageRecord>,
}

static ACTIVE: AtomicBool = AtomicBool::new(false);
static STAGE_PEAK: AtomicU64 = AtomicU64::new(0);
static RECORDER: Mutex<Option<Recorder>> = Mutex::new(None);

/// Growth of resident memory inside one stage that is reported as it
/// happens, so that a killed process leaves its trajectory.
const GROWTH_STEP_BYTES: u64 = 128 << 20;
const SAMPLE: Duration = Duration::from_millis(100);

/// Switches the record on for this process and starts the sampler.
pub fn start() {
    let mut recorder = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    if recorder.is_some() {
        return;
    }
    *recorder = Some(Recorder::default());
    ACTIVE.store(true, Ordering::Release);
    drop(recorder);
    // The sampler only reads the process's own counters.
    let _ = std::thread::Builder::new()
        .name("build-stage".into())
        .spawn(|| {
            let mut reported = 0u64;
            let mut stage = "";
            while ACTIVE.load(Ordering::Acquire) {
                let rss = resident_bytes();
                STAGE_PEAK.fetch_max(rss, Ordering::AcqRel);
                let (current, counts) = RECORDER
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .as_ref()
                    .and_then(|r| {
                        r.open.as_ref().map(|open| {
                            (open.stage, serde_json::to_string(&open.counts).unwrap_or_default())
                        })
                    })
                    .unwrap_or(("", String::new()));
                if current != stage {
                    stage = current;
                    reported = rss;
                } else if rss >= reported.saturating_add(GROWTH_STEP_BYTES) {
                    reported = rss;
                    // The stage's counts so far: how far it had got when its
                    // memory reached this.
                    eprintln!(
                        "build-stage-growth {{\"stage\":\"{stage}\",\"rss_bytes\":{rss},\"counts\":{counts}}}"
                    );
                }
                std::thread::sleep(SAMPLE);
            }
        });
}

fn close(recorder: &mut Recorder) {
    let Some(open) = recorder.open.take() else {
        return;
    };
    let rss = resident_bytes();
    let record = StageRecord {
        stage: open.stage.into(),
        seconds: open.since.elapsed().as_secs_f64(),
        rss_bytes: rss,
        stage_peak_rss_bytes: STAGE_PEAK.load(Ordering::Acquire).max(rss),
        process_peak_rss_bytes: peak_resident_bytes().max(rss),
        counts: open.counts,
    };
    if let Ok(line) = serde_json::to_string(&record) {
        eprintln!("build-stage {line}");
    }
    recorder.done.push(record);
}

/// Ends the stage that is running and begins `stage`.
pub fn enter(stage: &'static str) {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    let mut guard = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(recorder) = guard.as_mut() else {
        return;
    };
    close(recorder);
    let rss = resident_bytes();
    STAGE_PEAK.store(rss, Ordering::Release);
    eprintln!("build-stage-begin {{\"stage\":\"{stage}\",\"rss_bytes\":{rss}}}");
    recorder.open = Some(Open {
        stage,
        since: Instant::now(),
        counts: BTreeMap::new(),
    });
}

/// A count of the running stage (the last value given for `key`).
pub fn count(key: &str, value: usize) {
    if !ACTIVE.load(Ordering::Acquire) {
        return;
    }
    if let Some(open) = RECORDER
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
        .and_then(|r| r.open.as_mut())
    {
        open.counts.insert(key.into(), value as u64);
    }
}

/// Ends the running stage and returns every stage of the build, in order.
pub fn finish() -> Vec<StageRecord> {
    if !ACTIVE.load(Ordering::Acquire) {
        return Vec::new();
    }
    let mut guard = RECORDER.lock().unwrap_or_else(|e| e.into_inner());
    let Some(recorder) = guard.as_mut() else {
        return Vec::new();
    };
    close(recorder);
    recorder.done.clone()
}

/// Resident memory of this process now; 0 where the platform does not say.
pub fn resident_bytes() -> u64 {
    #[cfg(target_os = "linux")]
    {
        let pages = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1)?.parse::<u64>().ok())
            .unwrap_or(0);
        // SAFETY: sysconf reads a constant of the running system.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        pages.saturating_mul(u64::try_from(page).unwrap_or(0))
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: `info` is a plain C struct the call fills up to its size.
        unsafe {
            let mut info: libc::proc_taskinfo = std::mem::zeroed();
            let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
            let written = libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                (&raw mut info).cast(),
                size,
            );
            if written == size { info.pti_resident_size } else { 0 }
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

/// The operating system's high-water mark of this process's resident
/// memory; 0 where the platform does not say.
pub fn peak_resident_bytes() -> u64 {
    #[cfg(unix)]
    {
        // SAFETY: `usage` is a plain C struct the call fills.
        let maximum = unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            if libc::getrusage(libc::RUSAGE_SELF, &raw mut usage) != 0 {
                return 0;
            }
            u64::try_from(usage.ru_maxrss).unwrap_or(0)
        };
        // Linux reports kilobytes, macOS bytes.
        if cfg!(target_os = "macos") { maximum } else { maximum.saturating_mul(1024) }
    }
    #[cfg(not(unix))]
    {
        0
    }
}
