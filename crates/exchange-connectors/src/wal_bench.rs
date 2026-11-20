//! Offline WAL write benchmark of the disk a service would run on.
//!
//! Writes through the service's own journal path: per public record one
//! evidence WAL record and `core_records_per_record` core WAL records, both
//! deferred under the configured group commit, the core WAL behind the
//! evidence fsync barrier (every core fsync first commits the evidence WAL),
//! and commits whenever either journal's bound is reached, as the service
//! loop does. Segments rotate at the configured size. Everything is written
//! under a fresh directory inside the one given, which is removed afterwards
//! (also on error). No network, no credentials, no service state touched.
use crate::{Result, daemon::GroupCommitConfig};
use mm_core::journal::{Class, GroupCommit, Journal};
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone)]
pub struct Options {
    /// Existing directory on the disk for measurement.
    pub directory: PathBuf,
    /// Public records to write.
    pub records: u64,
    /// Filler bytes in each evidence record's payload.
    pub record_bytes: usize,
    pub core_records_per_record: u32,
    /// Filler bytes in each core record's payload.
    pub core_record_bytes: usize,
    pub group: GroupCommitConfig,
    /// Segment size of both journals; None: one file each.
    pub segment_bytes: Option<u64>,
    /// Journal record bound (`maximum_record_bytes`).
    pub maximum_record_bytes: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct Latency {
    pub mean: f64,
    pub p50: f64,
    pub p99: f64,
    pub max: f64,
}

#[derive(Debug, Clone, Serialize)]
pub struct PerJournal {
    pub evidence: u64,
    pub core: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub directory: PathBuf,
    pub records: u64,
    pub core_records: u64,
    pub record_bytes: usize,
    pub core_record_bytes: usize,
    pub group_commit: GroupCommitConfig,
    pub segment_bytes: Option<u64>,
    pub elapsed_s: f64,
    /// Public records per second (each with its evidence and core records).
    pub records_per_s: f64,
    /// Record steps in which at least one fsync ran.
    pub commits: u64,
    /// Duration of those steps: what one durable batch costs the service loop.
    pub commit_latency_ms: Latency,
    pub fsyncs: PerJournal,
    pub evidence_bytes: u64,
    pub core_bytes: u64,
    /// Mean frame size (header, framing and payload).
    pub mean_frame_bytes: PerJournal,
    /// Segment files written per journal (segment 0 included).
    pub segments: PerJournal,
    pub required_records_per_s: Option<f64>,
    pub passed: Option<bool>,
}

/// Removes the bench directory when dropped.
struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let rank = ((sorted.len() as f64) * q).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn counting_barrier(count: &Arc<AtomicU64>) -> mm_core::journal::Barrier {
    let count = count.clone();
    Box::new(move || {
        count.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })
}

fn segment_files(directory: &Path, name: &str) -> Result<u64> {
    let mut n = 0;
    for entry in std::fs::read_dir(directory).map_err(|e| e.to_string())? {
        let file = entry.map_err(|e| e.to_string())?.file_name();
        let file = file.to_string_lossy();
        if file == name
            || file
                .strip_prefix(name)
                .and_then(|s| s.strip_prefix(".seg"))
                .is_some_and(|d| d.bytes().all(|b| b.is_ascii_digit()))
        {
            n += 1;
        }
    }
    Ok(n)
}

pub fn run(options: &Options) -> Result<Report> {
    if options.records == 0 {
        return Err("wal-bench needs at least one record".into());
    }
    if !options.directory.is_dir() {
        return Err(format!(
            "wal-bench directory {} does not exist",
            options.directory.display()
        ));
    }
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| e.to_string())?
        .as_nanos();
    let directory = options
        .directory
        .join(format!("wal-bench-{}-{stamp}", std::process::id()));
    let mut builder = std::fs::DirBuilder::new();
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(&directory).map_err(|e| e.to_string())?;
    let _scratch = Scratch(directory.clone());
    let measured = measure(options, &directory)?;
    Ok(Report {
        directory: options.directory.clone(),
        ..measured
    })
}

fn measure(options: &Options, directory: &Path) -> Result<Report> {
    let evidence_fsyncs = Arc::new(AtomicU64::new(0));
    let core_fsyncs = Arc::new(AtomicU64::new(0));
    let group = options.group.enabled.then(|| GroupCommit {
        maximum_records: options.group.maximum_records,
        maximum_age: Duration::from_millis(options.group.maximum_age_ms),
        ..GroupCommit::default()
    });
    let mut evidence = Journal::create(
        &directory.join("evidence.wal"),
        options.maximum_record_bytes,
    )?;
    evidence.set_segment_bytes(options.segment_bytes)?;
    evidence.set_barrier(counting_barrier(&evidence_fsyncs));
    let mut core = Journal::create(&directory.join("core.wal"), options.maximum_record_bytes)?;
    core.set_segment_bytes(options.segment_bytes)?;
    if let Some(group) = group {
        evidence.set_group_commit(group)?;
        core.set_group_commit(group)?;
    }
    let evidence = Arc::new(Mutex::new(evidence));
    {
        // The service's barrier: raw evidence is durable before any core
        // record derived from it.
        let evidence = evidence.clone();
        let count = core_fsyncs.clone();
        core.set_barrier(Box::new(move || {
            count.fetch_add(1, Ordering::Relaxed);
            evidence
                .lock()
                .map_err(|_| "evidence journal lock poisoned")?
                .commit()
        }));
    }
    let lock = || {
        evidence
            .lock()
            .map_err(|_| "evidence journal lock poisoned")
    };
    let evidence_filler = "e".repeat(options.record_bytes);
    let core_filler = "c".repeat(options.core_record_bytes);
    let fsyncs = || evidence_fsyncs.load(Ordering::Relaxed) + core_fsyncs.load(Ordering::Relaxed);
    let mut latencies = Vec::new();
    let started = Instant::now();
    for i in 0..options.records {
        let before = fsyncs();
        let step = Instant::now();
        let record = serde_json::json!({"Bench": {"i": i, "fill": evidence_filler}});
        if group.is_some() {
            lock()?.append_deferred(&record, Class::Routine)?;
        } else {
            lock()?.append(&record)?;
        }
        for j in 0..options.core_records_per_record {
            let record = serde_json::json!({"Bench": {"i": i, "j": j, "fill": core_filler}});
            if group.is_some() {
                core.append_deferred(&record, Class::Routine)?;
            } else {
                core.append(&record)?;
            }
        }
        if core.commit_due() || lock()?.commit_due() {
            lock()?.commit()?;
            core.commit()?;
        }
        if fsyncs() != before {
            latencies.push(ms(step.elapsed()));
        }
    }
    let before = fsyncs();
    let step = Instant::now();
    lock()?.commit()?;
    core.commit()?;
    if fsyncs() != before {
        latencies.push(ms(step.elapsed()));
    }
    let elapsed = started.elapsed().as_secs_f64();
    let core_records = options.records * u64::from(options.core_records_per_record);
    let evidence_bytes = lock()?.appended_bytes();
    let core_bytes = core.appended_bytes();
    drop(core);
    let segments = PerJournal {
        evidence: segment_files(directory, "evidence.wal")?,
        core: segment_files(directory, "core.wal")?,
    };
    let commits = latencies.len() as u64;
    let mean = latencies.iter().sum::<f64>() / latencies.len().max(1) as f64;
    latencies.sort_by(f64::total_cmp);
    Ok(Report {
        directory: directory.to_path_buf(),
        records: options.records,
        core_records,
        record_bytes: options.record_bytes,
        core_record_bytes: options.core_record_bytes,
        group_commit: options.group,
        segment_bytes: options.segment_bytes,
        elapsed_s: elapsed,
        records_per_s: options.records as f64 / elapsed.max(f64::MIN_POSITIVE),
        commits,
        commit_latency_ms: Latency {
            mean,
            p50: quantile(&latencies, 0.5),
            p99: quantile(&latencies, 0.99),
            max: latencies.last().copied().unwrap_or(0.0),
        },
        fsyncs: PerJournal {
            evidence: evidence_fsyncs.load(Ordering::Relaxed),
            core: core_fsyncs.load(Ordering::Relaxed),
        },
        evidence_bytes,
        core_bytes,
        mean_frame_bytes: PerJournal {
            evidence: evidence_bytes / options.records,
            core: core_bytes / core_records.max(1),
        },
        segments,
        required_records_per_s: None,
        passed: None,
    })
}
