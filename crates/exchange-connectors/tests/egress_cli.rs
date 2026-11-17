//! Startup gates through the real binary. Nothing here reaches a venue: every
//! case must be refused before DNS or connect.
use std::{
    net::TcpListener,
    path::Path,
    process::{Command, Output},
};

const PROXY_VARIABLES: [&str; 6] = [
    "ALL_PROXY",
    "all_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
];

fn cli(arguments: &[&str], environment: &[(&str, &str)]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_exchange-connectors"));
    command.args([
        "--venue",
        "binance",
        "--symbol",
        "BTCUSDC",
        "--timeout-ms",
        "500",
    ]);
    command.args(arguments);
    for name in PROXY_VARIABLES {
        command.env_remove(name);
    }
    command.envs(environment.iter().copied());
    command.output().unwrap()
}
fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}
fn halt_file(directory: &Path) -> std::path::PathBuf {
    let path = directory.join("compliance_halt.json");
    std::fs::write(
        &path,
        br#"{"version":1,"signal":"http_451","status":451,"host":"demo-fapi.binance.com"}"#,
    )
    .unwrap();
    path
}
fn sha256(path: &Path) -> String {
    exchange_connectors::hash(&std::fs::read(path).unwrap())
}

#[test]
fn query_under_environment_proxy_is_refused_and_never_reaches_the_proxy() {
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let url = format!("http://{}", proxy.local_addr().unwrap());
    for name in PROXY_VARIABLES {
        let output = cli(&["query", "instruments"], &[(name, &url)]);
        assert!(!output.status.success());
        assert!(
            proxy.accept().is_err(),
            "{name}: the request was routed through the environment proxy"
        );
        let text = stderr(&output);
        assert!(text.contains(name) && text.contains("proxy"), "{text}");
    }
}

#[test]
fn standing_halt_file_refuses_query_capture_serve_and_watchdog() {
    let state = tempfile::tempdir().unwrap();
    let directory = state.path().to_str().unwrap();
    let halt = halt_file(state.path());
    let digest = sha256(&halt);
    let capture = state.path().join("capture.ndjson");
    for arguments in [
        vec!["query", "instruments", "--state-dir", directory],
        vec![
            "capture",
            "--output",
            capture.to_str().unwrap(),
            "--seconds",
            "1",
            "--reconnects",
            "0",
            "--state-dir",
            directory,
        ],
    ] {
        let output = cli(&arguments, &[]);
        let text = stderr(&output);
        assert!(!output.status.success(), "{arguments:?}");
        assert!(text.contains("compliance halt file"), "{text}");
        assert!(text.contains(&digest), "{text}");
    }
    assert!(!capture.exists(), "capture started despite the halt file");

    // The service derives its state directory from core_wal and must refuse
    // before creating either WAL.
    let mut config: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    for (key, name) in [
        ("core_wal", "core.wal"),
        ("evidence_wal", "evidence.wal"),
        ("stop_file", "stop"),
    ] {
        config[key] = state.path().join(name).to_str().unwrap().into();
    }
    // This fixture exercises the later egress halt, so retain the actual
    // public broker capabilities required by current service validation.
    for key in ["ws_connect", "ws_message", "public_read"] {
        config["core"]["requests"]["command_costs"][key] = serde_json::json!({"account": 1});
    }
    let path = state.path().join("service.json");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let output = cli(
        &[
            "real",
            "--config",
            path.to_str().unwrap(),
            "--approved-config-sha256",
            &sha256(&path),
            "--seconds",
            "1",
        ],
        &[],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("compliance halt file"),
        "{}",
        stderr(&output)
    );
    assert!(!state.path().join("core.wal").exists());
    assert!(!state.path().join("evidence.wal").exists());

    let emergency = tempfile::tempdir().unwrap();
    let output = cli(
        &[
            "watchdog",
            "--config",
            path.to_str().unwrap(),
            "--approved-config-sha256",
            &sha256(&path),
            "--emergency-wal",
            emergency.path().join("core.wal").to_str().unwrap(),
            "--emergency-evidence",
            emergency.path().join("evidence.wal").to_str().unwrap(),
            "--seconds",
            "1",
        ],
        &[],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("compliance halt file"),
        "{}",
        stderr(&output)
    );
    assert_eq!(std::fs::read_dir(emergency.path()).unwrap().count(), 0);
}

#[test]
fn serve_under_environment_proxy_is_refused_before_wal_creation() {
    let state = tempfile::tempdir().unwrap();
    let mut config: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    for (key, name) in [
        ("core_wal", "core.wal"),
        ("evidence_wal", "evidence.wal"),
        ("stop_file", "stop"),
    ] {
        config[key] = state.path().join(name).to_str().unwrap().into();
    }
    // This fixture exercises the later egress halt, so retain the actual
    // public broker capabilities required by current service validation.
    for key in ["ws_connect", "ws_message", "public_read"] {
        config["core"]["requests"]["command_costs"][key] = serde_json::json!({"account": 1});
    }
    let path = state.path().join("service.json");
    std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
    let output = cli(
        &[
            "real",
            "--config",
            path.to_str().unwrap(),
            "--approved-config-sha256",
            &sha256(&path),
            "--seconds",
            "1",
        ],
        &[("https_proxy", "http://127.0.0.1:9")],
    );
    assert!(!output.status.success());
    assert!(
        stderr(&output).contains("https_proxy"),
        "{}",
        stderr(&output)
    );
    assert!(!state.path().join("core.wal").exists());
}

#[test]
fn clear_requires_matching_sha256_and_archives_instead_of_deleting() {
    let state = tempfile::tempdir().unwrap();
    let directory = state.path().to_str().unwrap();
    let halt = halt_file(state.path());
    let content = std::fs::read(&halt).unwrap();
    let digest = sha256(&halt);

    let wrong = "0".repeat(64);
    let output = cli(
        &[
            "clear-compliance-halt",
            "--state-dir",
            directory,
            "--sha256",
            &wrong,
        ],
        &[],
    );
    assert!(!output.status.success());
    assert!(stderr(&output).contains("sha256 does not match"));
    assert_eq!(std::fs::read(&halt).unwrap(), content);

    let output = cli(
        &[
            "clear-compliance-halt",
            "--state-dir",
            directory,
            "--sha256",
            &digest,
        ],
        &[],
    );
    assert!(output.status.success(), "{}", stderr(&output));
    assert!(!halt.exists());
    let archived: Vec<_> = std::fs::read_dir(state.path())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(archived.len(), 1);
    let name = archived[0].file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("compliance_halt.cleared-") && name.ends_with(".json"));
    assert_eq!(std::fs::read(&archived[0]).unwrap(), content);

    // Nothing left to clear; a second attempt is an error, not a silent success.
    let output = cli(
        &[
            "clear-compliance-halt",
            "--state-dir",
            directory,
            "--sha256",
            &digest,
        ],
        &[],
    );
    assert!(!output.status.success());
}
