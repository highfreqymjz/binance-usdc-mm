//! Offline persistence throughput of the public-only service.
//!
//! A synthetic Binance book stream (one snapshot, then minified deltas shaped
//! like recorded Binance traffic) is pushed through `daemon::run_with` as fast as
//! the bounded ingress queue accepts it. Every record takes the production
//! path: evidence WAL, `Session::public_at`, the core WAL and health. No
//! network, no credentials, no execution.
//!
//! `cargo test --release -p exchange-connectors throughput -- --ignored --nocapture`
use crate::stream::{Options, Record};
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

const SNAPSHOT: &str =
    r#"{"lastUpdateId":1000,"bids":[["50000.0","1.000"]],"asks":[["50010.0","1.000"]]}"#;

fn delta(i: u64) -> String {
    // Alternating levels on both sides, as live deltas do.
    let side = if i.is_multiple_of(2) { "buy" } else { "sell" };
    let price = if side == "buy" { "50000.0" } else { "50010.0" };
    serde_json::json!({"e":"depthUpdate","s":"BTCUSDC","U":999+i,"u":1000+i,"pu":999+i,
        "b":if side == "buy" { vec![[price, "1.000"]] } else { vec![] },
        "a":if side == "sell" { vec![[price, "1.000"]] } else { vec![] },
        "E":1612269825817u64 + i,"T":1612269825817u64 + i})
    .to_string()
}

#[derive(Debug)]
struct Flood {
    records: u64,
    first_ns: Arc<AtomicU64>,
}
impl crate::ExecutionAdapter for Flood {
    fn key(&self) -> &str {
        "binance"
    }
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> crate::Result<()>,
    ) -> crate::Result<()> {
        let now = || options.base_ns + u64::try_from(options.origin.elapsed().as_nanos()).unwrap();
        self.first_ns.store(now(), Ordering::Relaxed);
        for i in 0..self.records {
            let raw = if i == 0 {
                SNAPSHOT.to_owned()
            } else {
                delta(i)
            };
            loop {
                let record = Record {
                    venue: options.venue,
                    environment: options.environment,
                    symbol: options.symbol.clone(),
                    connection: 0,
                    receive_ns: now(),
                    kind: "public".into(),
                    payload: serde_json::from_str(&raw).unwrap(),
                    raw: Some(raw.clone()),
                };
                // A full queue is back-pressure here, not a lost connection.
                match callback(record) {
                    Ok(()) => break,
                    Err(_) if options.stop.load(Ordering::Relaxed) => return Ok(()),
                    Err(_) => std::thread::sleep(Duration::from_micros(50)),
                }
            }
        }
        Ok(())
    }
    fn prepare(
        &self,
        _: &crate::execution::Binding,
        _: &mm_core::engine::State,
        _: &mm_core::joint::control::Command,
    ) -> crate::Result<crate::execution::WireRequest> {
        Err("fixture".into())
    }
    fn query_request(
        &self,
        _: &crate::execution::Binding,
        _: &crate::rest::Client,
        _: crate::rest::Query,
        _: Option<&str>,
    ) -> crate::Result<(crate::execution::WireRequest, bool)> {
        Err("fixture".into())
    }
    fn capabilities(
        &self,
        _: &crate::execution::Binding,
    ) -> crate::Result<mm_core::contracts::Capabilities> {
        Err("fixture".into())
    }
}

pub(crate) struct Measured {
    pub records: u64,
    pub seconds: f64,
    /// Every core byte written: retained and archived segments.
    pub core_bytes: u64,
    pub evidence_bytes: u64,
    /// Core WAL left in place at the end (not archived, no checkpoints):
    /// what the byte budget counts.
    pub core_active_bytes: u64,
    pub checkpoint_bytes: u64,
}
impl Measured {
    pub fn per_second(&self) -> f64 {
        self.records as f64 / self.seconds
    }
    pub fn bytes_per_record(&self) -> f64 {
        (self.core_bytes + self.evidence_bytes) as f64 / self.records as f64
    }
}

fn in_place(dir: &Path, name: &str, checkpoints: bool) -> u64 {
    std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            file.starts_with(name) && file.contains(".ckpt") == checkpoints
        })
        .map(|e| e.metadata().unwrap().len())
        .sum::<u64>()
}

fn wal_bytes(dir: &Path, name: &str) -> u64 {
    in_place(dir, name, false)
        + std::fs::read_dir(dir.join("archive"))
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter(|e| e.file_name().to_string_lossy().starts_with(name))
                    .map(|e| e.metadata().unwrap().len())
                    .sum()
            })
            .unwrap_or(0)
}

pub(crate) fn run(records: u64, edit: impl FnOnce(&mut serde_json::Value)) -> Measured {
    let mut v: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let t = tempfile::tempdir().unwrap();
    v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
    v["maximum_core_wal_bytes"] = (8u64 << 30).into();
    v["maximum_evidence_wal_bytes"] = (8u64 << 30).into();
    // The flood pushes faster than any live feed. A full queue would count as
    // a public overload and shed the connection, so the queue holds it all.
    // Likewise a backlog older than the shedding bound: one fsync per record
    // is slower than the flood for a long time.
    v["queue_capacity"] = (records + 16).into();
    v["public_overload"] = serde_json::json!({"maximum_backlog_ms": 3_600_000u64});
    edit(&mut v);
    let config: super::ConfigFile = serde_json::from_value(v).unwrap();
    let first_ns = Arc::new(AtomicU64::new(0));
    let mut registry = crate::registry::AdapterRegistry::new();
    registry.register(
        "binance".into(),
        Box::new(Flood {
            records,
            first_ns: first_ns.clone(),
        }),
    );
    let started = Instant::now();
    let report = super::run_with(config, false, None, None, Arc::new(registry)).unwrap();
    let seconds = started.elapsed().as_secs_f64();
    assert_eq!(report.records, records);
    assert_eq!(report.failures, 0);
    Measured {
        records,
        seconds,
        core_bytes: wal_bytes(t.path(), "core.wal"),
        evidence_bytes: wal_bytes(t.path(), "raw.wal"),
        core_active_bytes: in_place(t.path(), "core.wal", false),
        checkpoint_bytes: in_place(t.path(), "core.wal", true),
    }
}

/// Sustained rate measured in the Binance throughput profile (1 190-1 880 records/s).
const XBT_RECORDS_PER_SECOND: f64 = 1200.0;

fn print(label: &str, m: &Measured) {
    let per_minute_at_xbt = m.bytes_per_record() * XBT_RECORDS_PER_SECOND * 60.0 / 1e6;
    let core_per_minute =
        m.core_bytes as f64 / m.records as f64 * XBT_RECORDS_PER_SECOND * 60.0 / 1e6;
    eprintln!(
        "{label}: {} records in {:.2} s = {:.0} records/s; core {:.0} B/rec, evidence {:.0} B/rec, total {:.0} B/rec; at {XBT_RECORDS_PER_SECOND} rec/s core {core_per_minute:.1} MB/min, total {:.1} MB/min",
        m.records,
        m.seconds,
        m.per_second(),
        m.core_bytes as f64 / m.records as f64,
        m.evidence_bytes as f64 / m.records as f64,
        m.bytes_per_record(),
        per_minute_at_xbt
    );
    eprintln!(
        "{label}: core WAL in place at the end {:.1} MiB of {:.1} MiB written; checkpoints {:.1} KiB",
        m.core_active_bytes as f64 / 1048576.0,
        m.core_bytes as f64 / 1048576.0,
        m.checkpoint_bytes as f64 / 1024.0
    );
}

/// Benchmark: report only, numbers depend on the disk.
#[test]
#[ignore = "benchmark; run with --ignored --nocapture"]
fn throughput_public_book_stream() {
    let records = std::env::var("THROUGHPUT_RECORDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(5_000);
    let m = run(records, |_| {});
    print("group commit (default)", &m);
    let m = run(records.min(1_000), |v| {
        v["wal_group_commit"] = serde_json::json!({"enabled": false});
    });
    print("one fsync per record", &m);
    // Checkpoints at a small scale, so retirement shows within the run:
    // the core WAL in place stays near retained * interval + 3 segments.
    let m = run(records.max(100_000), |v| {
        v["core_wal_segment_bytes"] = (4u64 << 20).into();
        v["core_wal_checkpoint"] = serde_json::json!({
            "enabled": true, "every_records": 1_000_000_000u64,
            "every_bytes": 8u64 << 20, "retained": 2});
    });
    print("checkpoint every 8 MiB, 4 MiB segments", &m);
    assert!(m.core_active_bytes < 2 * (8 << 20) + 3 * (4 << 20) + (1 << 20));
}

/// Replays recorded public frames (an evidence WAL of a live run) at full
/// speed through the production service path.
#[derive(Debug)]
struct Recorded {
    frames: Arc<Vec<(String, String)>>,
}
impl crate::ExecutionAdapter for Recorded {
    fn key(&self) -> &str {
        "binance"
    }
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> crate::Result<()>,
    ) -> crate::Result<()> {
        let now = || options.base_ns + u64::try_from(options.origin.elapsed().as_nanos()).unwrap();
        for (kind, raw) in self.frames.iter() {
            loop {
                let record = Record {
                    venue: options.venue,
                    environment: options.environment,
                    symbol: options.symbol.clone(),
                    connection: 0,
                    receive_ns: now(),
                    kind: kind.clone(),
                    payload: serde_json::Value::Null,
                    raw: Some(raw.clone()),
                };
                match callback(record) {
                    Ok(()) => break,
                    Err(_) if options.stop.load(Ordering::Relaxed) => return Ok(()),
                    Err(_) => std::thread::sleep(Duration::from_micros(50)),
                }
            }
        }
        Ok(())
    }
    fn prepare(
        &self,
        _: &crate::execution::Binding,
        _: &mm_core::engine::State,
        _: &mm_core::joint::control::Command,
    ) -> crate::Result<crate::execution::WireRequest> {
        Err("fixture".into())
    }
    fn query_request(
        &self,
        _: &crate::execution::Binding,
        _: &crate::rest::Client,
        _: crate::rest::Query,
        _: Option<&str>,
    ) -> crate::Result<(crate::execution::WireRequest, bool)> {
        Err("fixture".into())
    }
    fn capabilities(
        &self,
        _: &crate::execution::Binding,
    ) -> crate::Result<mm_core::contracts::Capabilities> {
        Err("fixture".into())
    }
}

/// Public frames of the evidence WAL at `dir/evidence.wal` (with its
/// continuation segments in place), from the first book snapshot on.
fn recorded_frames(dir: &Path, limit: usize) -> Vec<(String, String)> {
    let mut frames = Vec::new();
    let mut started = false;
    for row in mm_core::journal::Journal::reader(&dir.join("evidence.wal"), 1 << 22).unwrap() {
        let row = row.unwrap();
        let Ok(super::Evidence::Input(record)) = serde_json::from_value(row.payload) else {
            continue;
        };
        let Some(raw) = record.raw else { continue };
        if record.kind != "public" {
            continue;
        }
        started |= raw.contains("\"book_snapshot\"");
        if started {
            frames.push((record.kind, raw));
        }
        if frames.len() >= limit {
            break;
        }
    }
    frames
}

/// Benchmark on recorded live frames: THROUGHPUT_EVIDENCE_DIR holds a live
/// run's `evidence.wal` and its first continuation segments; the service
/// configuration is that run's (THROUGHPUT_CONFIG), with its paths moved
/// to a temporary directory. Prints records/s and the run log's per-stage
/// averages.
#[test]
#[ignore = "benchmark on recorded frames; run with --ignored --nocapture"]
fn throughput_recorded_frames() {
    let (Ok(dir), Ok(config)) = (
        std::env::var("THROUGHPUT_EVIDENCE_DIR"),
        std::env::var("THROUGHPUT_CONFIG"),
    ) else {
        eprintln!("set THROUGHPUT_EVIDENCE_DIR and THROUGHPUT_CONFIG");
        return;
    };
    let limit = std::env::var("THROUGHPUT_RECORDS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(200_000);
    let frames = Arc::new(recorded_frames(Path::new(&dir), limit));
    let records = frames.len() as u64;
    let mut v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    let t = tempfile::tempdir().unwrap();
    v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
    v["runlog"] =
        serde_json::json!({"directory": t.path().join("runlog"), "latency_window_ms": 1000});
    v["alerts"] = serde_json::Value::Null;
    v["binding"]["environment"] = "demo".into();
    v["queue_capacity"] = (records + 16).into();
    v["public_overload"] = serde_json::json!({"maximum_backlog_ms": 3_600_000u64});
    if let Ok(group) = std::env::var("THROUGHPUT_GROUP_COMMIT") {
        v["wal_group_commit"] = serde_json::from_str(&group).unwrap();
    }
    let mut registry = crate::registry::AdapterRegistry::new();
    registry.register("binance".into(), Box::new(Recorded { frames }));
    let config: super::ConfigFile = serde_json::from_value(v).unwrap();
    let started = Instant::now();
    let report = super::run_with(config, false, None, None, Arc::new(registry)).unwrap();
    let seconds = started.elapsed().as_secs_f64();
    assert_eq!(report.records, records);
    let mut totals: std::collections::BTreeMap<String, (f64, f64)> = Default::default();
    for entry in std::fs::read_dir(t.path().join("runlog")).unwrap() {
        let path = entry.unwrap().path();
        if !path.to_string_lossy().ends_with(".ndjson") {
            continue;
        }
        for line in std::fs::read_to_string(path).unwrap().lines() {
            let r: serde_json::Value = serde_json::from_str(line).unwrap();
            if r["category"] == "latency" && r["values"]["sum_ns"].is_number() {
                let e = totals
                    .entry(r["reason"].as_str().unwrap().into())
                    .or_default();
                e.0 += r["values"]["sum_ns"].as_f64().unwrap();
                e.1 += r["values"]["count"].as_f64().unwrap();
            }
        }
    }
    eprintln!(
        "recorded frames: {records} records in {seconds:.2} s = {:.0} records/s, failures {}",
        records as f64 / seconds,
        report.failures
    );
    for (stage, (sum, count)) in totals {
        eprintln!(
            "  {stage}: {count:.0} x {:.1} us = {:.2} s",
            sum / count.max(1.0) / 1e3,
            sum / 1e9
        );
    }
}
