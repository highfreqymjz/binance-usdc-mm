//! `deploy/bin/mm-mkconfig.py` writes shadow configs that the service's own
//! checks accept: the config loads and validates, and its bound contract
//! matches the venue rules it was derived from (`instrument::validate`, the
//! check recovery runs against `query instruments`). Inputs: the Kraken
//! instruments snapshot in `deploy/tests/fixtures` (live, trimmed) and the
//! Binance documentation exchangeInfo sample made USDC (see that README).
//! Needs `python3` on PATH; offline.
use exchange_connectors::{daemon, instrument};
use std::{path::Path, process::Command};

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn mkconfig(venue: &str, symbol: &str, instruments: &Path, out: &Path) -> daemon::ConfigFile {
    let example = root().join(format!("examples/{venue}-shadow.json"));
    let status = Command::new("python3")
        .arg("-I")
        .arg(root().join("deploy/bin/mm-mkconfig.py"))
        .args(["--venue", venue, "--symbol", symbol, "--instruments"])
        .arg(instruments)
        .arg("--example")
        .arg(example)
        .arg("--out")
        .arg(out)
        .output()
        .expect("python3 is needed for this test");
    assert!(
        status.status.success(),
        "{}",
        String::from_utf8_lossy(&status.stderr)
    );
    daemon::load(&out.join("config.json"), 1 << 22).unwrap()
}

#[test]
fn kraken_configs_from_the_instruments_snapshot_pass_the_service_checks() {
    let t = tempfile::tempdir().unwrap();
    let snapshot = root().join("deploy/tests/fixtures/kraken-instruments.json");
    let raw = std::fs::read(&snapshot).unwrap();
    for symbol in ["PF_XBTUSD", "PF_LINKUSD", "PF_ZECUSD"] {
        let config = mkconfig("kraken", symbol, &snapshot, &t.path().join(symbol));
        config.validate().unwrap();
        instrument::validate(&config.binding, &raw).unwrap();
        assert_eq!(config.binding.contract.identity.instrument, symbol);
        assert!(!config.private && config.execution.is_none());
    }
}

#[test]
fn a_binance_config_from_exchange_info_passes_the_service_checks() {
    let t = tempfile::tempdir().unwrap();
    let mut info: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            root().join("crates/exchange-connectors/tests/fixtures/binance/exchangeInfo.json"),
        )
        .unwrap(),
    )
    .unwrap();
    let s = &mut info["symbols"][0];
    s["symbol"] = "BTCUSDC".into();
    s["pair"] = "BTCUSDC".into();
    s["quoteAsset"] = "USDC".into();
    s["marginAsset"] = "USDC".into();
    let path = t.path().join("info.json");
    let raw = serde_json::to_vec(&info).unwrap();
    std::fs::write(&path, &raw).unwrap();
    let config = mkconfig("binance", "BTCUSDC", &path, &t.path().join("run"));
    config.validate().unwrap();
    instrument::validate(&config.binding, &raw).unwrap();
    // The placeholder grid of the example would not have passed.
    let example = daemon::load(&root().join("examples/binance-shadow.json"), 1 << 22).unwrap();
    assert!(instrument::validate(&example.binding, &raw).is_err());
}
