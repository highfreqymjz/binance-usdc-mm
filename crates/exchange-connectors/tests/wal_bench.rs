//! `wal-bench`: offline WAL write benchmark on the disk under test. Writes
//! through the service's own journal path (evidence WAL plus core WAL behind
//! the evidence fsync barrier, group commit), then removes its files. No
//! network, no credentials.
use exchange_connectors::wal_bench;
use std::process::Command;

fn options(dir: &std::path::Path, records: u64) -> wal_bench::Options {
    wal_bench::Options {
        directory: dir.to_path_buf(),
        records,
        record_bytes: 300,
        core_records_per_record: 3,
        core_record_bytes: 160,
        group: exchange_connectors::daemon::GroupCommitConfig::default(),
        segment_bytes: Some(1 << 20),
        maximum_record_bytes: 1 << 16,
    }
}

fn entries(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect()
}

#[test]
fn a_small_bench_reports_rates_latencies_and_fsyncs_and_cleans_up() {
    let t = tempfile::tempdir().unwrap();
    let report = wal_bench::run(&options(t.path(), 2_000)).unwrap();
    assert_eq!(report.records, 2_000);
    assert_eq!(report.core_records, 6_000);
    assert!(report.records_per_s > 0.0);
    // Every commit syncs the evidence WAL first, then the core WAL.
    assert!(report.commits > 0);
    // A commit is a record step with at least one fsync. The evidence WAL
    // is usually among them, but a step whose evidence was already durable
    // (an age-bound commit a moment earlier) syncs the core WAL alone, so
    // only the sum bounds the commit count.
    assert!(report.fsyncs.evidence > 0);
    assert!(report.fsyncs.evidence + report.fsyncs.core >= report.commits);
    assert!(report.fsyncs.core > 0 && report.fsyncs.core <= report.commits);
    // Group commit: far fewer fsyncs than records.
    assert!(report.fsyncs.core < report.core_records);
    let l = &report.commit_latency_ms;
    assert!(l.p50 <= l.p99 && l.p99 <= l.max && l.max > 0.0);
    // 2 000 records of ~300 bytes cross the 1 MiB segment size.
    assert!(report.evidence_bytes > 1 << 19);
    assert!(report.segments.evidence > 1 || report.segments.core > 1);
    // The bench directory is gone; the disk under test is left as it was.
    assert!(entries(t.path()).is_empty(), "{:?}", entries(t.path()));
}

#[test]
fn a_missing_directory_or_empty_run_is_refused() {
    let t = tempfile::tempdir().unwrap();
    assert!(wal_bench::run(&options(&t.path().join("absent"), 10)).is_err());
    assert!(wal_bench::run(&options(t.path(), 0)).is_err());
    let mut small = options(t.path(), 10);
    small.record_bytes = 1 << 17;
    // A record above the journal bound fails, and still cleans up.
    assert!(wal_bench::run(&small).is_err());
    assert!(entries(t.path()).is_empty());
}

fn bench(dir: &std::path::Path, extra: &[&str]) -> (bool, serde_json::Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_exchange-connectors"))
        .args(["--venue", "kraken", "--symbol", "PF_XBTUSD", "wal-bench"])
        .args(["--dir", dir.to_str().unwrap(), "--records", "500"])
        .args(extra)
        .env_clear()
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json = stdout
        .lines()
        .next()
        .map(|l| serde_json::from_str(l).unwrap())
        .unwrap_or(serde_json::Value::Null);
    (
        out.status.success(),
        json,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn the_cli_reports_json_and_fails_below_the_required_rate() {
    let t = tempfile::tempdir().unwrap();
    let (ok, report, err) = bench(t.path(), &[]);
    assert!(ok, "{err}");
    assert_eq!(report["records"], 500);
    assert!(report["records_per_s"].as_f64().unwrap() > 0.0);
    assert_eq!(report["group_commit"]["maximum_records"], 1024);
    let (ok, report, err) = bench(t.path(), &["--require-records-per-s", "1e15"]);
    assert!(!ok);
    // The report is still printed, and the failure names the requirement.
    assert_eq!(report["records"], 500);
    assert_eq!(report["required_records_per_s"], 1e15);
    assert_eq!(report["passed"], false);
    assert!(err.contains("required"), "{err}");
    assert!(entries(t.path()).is_empty());
}

#[test]
fn the_cli_takes_group_commit_and_segment_sizes_from_a_service_config() {
    let t = tempfile::tempdir().unwrap();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("examples/kraken-shadow.json")).unwrap())
            .unwrap();
    v["wal_group_commit"]["maximum_records"] = 64.into();
    v["wal_group_commit"]["maximum_age_ms"] = 50.into();
    let config = t.path().join("config.json");
    std::fs::write(&config, serde_json::to_vec(&v).unwrap()).unwrap();
    let dir = t.path().join("disk");
    std::fs::create_dir(&dir).unwrap();
    let (ok, report, err) = bench(&dir, &["--config", config.to_str().unwrap()]);
    assert!(ok, "{err}");
    assert_eq!(report["group_commit"]["maximum_records"], 64);
    assert_eq!(report["group_commit"]["maximum_age_ms"], 50);
    assert_eq!(report["segment_bytes"], 67108864);
    // 500 records in batches of at most 64 need at least 8 commits.
    assert!(report["commits"].as_u64().unwrap() >= 8);
    assert!(entries(&dir).is_empty());
}
