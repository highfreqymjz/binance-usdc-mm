//! Offline WAL tools of the unified binary: `wal-checkpoint` writes a
//! checkpoint of a service's core WAL, `wal-verify` checks the chain and
//! every checkpoint. No network, no credentials.
use exchange_connectors::daemon;
use std::process::Command;

fn service_wal(dir: &std::path::Path) -> std::path::PathBuf {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut v: serde_json::Value =
        serde_json::from_slice(&std::fs::read(root.join("examples/kraken-service.json")).unwrap())
            .unwrap();
    v["core_wal"] = dir.join("core.wal").to_str().unwrap().into();
    v["evidence_wal"] = dir.join("raw.wal").to_str().unwrap().into();
    v["stop_file"] = dir.join("stop").to_str().unwrap().into();
    v["runlog"] = serde_json::Value::Null;
    v["alerts"] = serde_json::Value::Null;
    let c: daemon::ConfigFile = serde_json::from_value(v).unwrap();
    daemon::run(c, false, Some(std::time::Duration::ZERO)).unwrap();
    dir.join("core.wal")
}

fn tool(args: &[&str]) -> (bool, serde_json::Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_exchange-connectors"))
        .args(["--venue", "kraken", "--symbol", "PF_XBTUSD"])
        .args(args)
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
fn wal_checkpoint_then_wal_verify_agree_with_a_full_replay() {
    let t = tempfile::tempdir().unwrap();
    let wal = service_wal(t.path());
    let wal = wal.to_str().unwrap();
    let (ok, written, err) = tool(&["wal-checkpoint", "--wal", wal]);
    assert!(ok, "{err}");
    assert_eq!(written["base"], serde_json::Value::Null);
    let sequence = written["sequence"].as_u64().unwrap();
    assert!(sequence > 1);
    let (ok, report, err) = tool(&["wal-verify", "--wal", wal, "--full-replay"]);
    assert!(ok, "{err}");
    assert_eq!(report["consistent"], true);
    assert_eq!(report["resumable"], true);
    assert_eq!(report["head_sequence"], sequence);
    let checks = report["checkpoints"].as_array().unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0]["status"], "verified");
    assert_eq!(checks[0]["digest"], checks[0]["full_replay_digest"]);
    assert_eq!(checks[0]["head_digest"], report["full_replay"]);
    // The WAL belongs to another instrument than the command line names.
    let out = Command::new(env!("CARGO_BIN_EXE_exchange-connectors"))
        .args([
            "--venue",
            "kraken",
            "--symbol",
            "PF_ETHUSD",
            "wal-verify",
            "--wal",
            wal,
        ])
        .env_clear()
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("identity mismatch"));
    // A checkpoint that disagrees with the chain is reported, and the
    // command fails only when nothing can rebuild the state.
    std::fs::write(checks[0]["path"].as_str().unwrap(), b"BMMCKP01 damaged").unwrap();
    let (ok, report, err) = tool(&["wal-verify", "--wal", wal]);
    assert!(ok, "{err}");
    assert_eq!(report["checkpoints"][0]["status"], "invalid");
}
