//! Offline service run: the diagnostics run log explains why the service stopped.
use exchange_connectors::daemon;

fn read_records(dir: &std::path::Path) -> Vec<serde_json::Value> {
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("runlog-") && n.ends_with(".ndjson"))
        })
        .collect();
    names.sort();
    names
        .iter()
        .flat_map(|p| {
            std::fs::read_to_string(p)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect::<Vec<serde_json::Value>>()
        })
        .collect()
}

#[test]
fn offline_stop_records_start_trip_exit_and_incident() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut v: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root.join("tests/fixtures/binance-core-config.json")).unwrap(),
    )
    .unwrap();
    let t = tempfile::tempdir().unwrap();
    let logs = t.path().join("runlog");
    v["core_wal"] = t.path().join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = t.path().join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = t.path().join("stop").to_str().unwrap().into();
    v["runlog"] = serde_json::json!({ "directory": logs });
    let c: daemon::ConfigFile = serde_json::from_value(v).unwrap();
    let report = daemon::run(c, false, Some(std::time::Duration::ZERO)).unwrap();
    assert!(report.halted.iter().any(|h| h == "shutdown_requested"));

    let records = read_records(&logs);
    let reasons: Vec<&str> = records
        .iter()
        .map(|r| r["reason"].as_str().unwrap())
        .collect();
    let start = &records[0];
    assert_eq!(start["reason"], "process_start");
    assert_eq!(start["category"], "process");
    assert_eq!(start["values"]["pid"], std::process::id());
    assert_eq!(start["hash"].as_str().unwrap().len(), 64); // config hash
    let trip = records
        .iter()
        .find(|r| r["reason"] == "halt_shutdown_requested")
        .expect("shutdown trip is logged with its reason code");
    assert_eq!(trip["category"], "trip");
    assert!(trip["mono_ns"].as_u64().is_some() && trip["wall_ms"].as_u64().unwrap() > 0);
    assert!(reasons.iter().any(|r| r.starts_with("process_exit_")));
    let seqs: Vec<u64> = records.iter().map(|r| r["seq"].as_u64().unwrap()).collect();
    assert!(
        seqs.windows(2).all(|w| w[1] == w[0] + 1),
        "no drops: {seqs:?}"
    );

    let mut incidents: Vec<_> = std::fs::read_dir(&logs)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("incident-") && n.ends_with(".json"))
        })
        .collect();
    // read_dir order is unspecified; names sort chronologically.
    incidents.sort();
    let incident: serde_json::Value = incidents
        .iter()
        .map(|p| serde_json::from_slice::<serde_json::Value>(&std::fs::read(p).unwrap()).unwrap())
        .find(|v| v["trigger"] == "halt_shutdown_requested")
        .expect("incident for the shutdown trip");
    assert!(
        incident["summary"]["halted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h == "shutdown_requested")
    );
    assert!(
        incident["records"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["reason"] == "halt_shutdown_requested")
    );
}
