//! `deploy/bin/mm-mkconfig.py` writes shadow configs that the service's own
//! checks accept: the config loads and validates, and its bound contract
//! matches the venue rules it was derived from (`instrument::validate`, the
//! check recovery runs against `query instruments`). Input is a Binance
//! exchangeInfo fixture adapted to the configured USDC perpetual.
//! Needs `python3` on PATH; offline.
use exchange_connectors::{daemon, instrument};
use std::{path::Path, process::Command};

fn root() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn mkconfig(symbol: &str, instruments: &Path, out: &Path) -> daemon::ConfigFile {
    let example = root().join("examples/binance-shadow.json");
    let status = Command::new("python3")
        .arg("-I")
        .arg(root().join("deploy/bin/mm-mkconfig.py"))
        .args(["--venue", "binance", "--symbol", symbol, "--instruments"])
        .arg(instruments)
        .arg("--example")
        .arg(example)
        .arg("--out")
        .arg(out)
        .args([
            "--rules-refresh-ms",
            "10000",
            "--rules-valid-for-ms",
            "60000",
            "--transport-drain-ms",
            "10000",
            "--server-uncertainty-ms",
            "10",
            "--exclusive-request-scopes",
        ])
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
    let config = mkconfig("BTCUSDC", &path, &t.path().join("run"));
    config.validate().unwrap();
    instrument::validate(&config.binding, &raw).unwrap();
    // The placeholder grid of the example would not have passed.
    let example = daemon::load(&root().join("examples/binance-shadow.json"), 1 << 22).unwrap();
    assert!(instrument::validate(&example.binding, &raw).is_err());
}

#[test]
fn ticks_that_are_not_powers_of_ten_give_the_grid_the_service_checks() {
    // Synthetic Binance rule variations verify exact decimal-grid conversion.
    let t = tempfile::tempdir().unwrap();
    let baseline: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            root().join("crates/exchange-connectors/tests/fixtures/binance/exchangeInfo.json"),
        )
        .unwrap(),
    )
    .unwrap();
    for (tick, minimum, maximum, decimals, atoms) in [
        ("0.5", "0.5", "1000000.0", 1u8, 5i64),
        ("25", "25", "1000000", 0, 25),
        ("0.0025", "0.0025", "1000000.0000", 4, 25),
        ("0.000005", "0.000005", "1000000.000000", 6, 5),
    ] {
        let mut v = baseline.clone();
        let entry = &mut v["symbols"][0];
        entry["symbol"] = "BTCUSDC".into();
        entry["pair"] = "BTCUSDC".into();
        entry["quoteAsset"] = "USDC".into();
        entry["marginAsset"] = "USDC".into();
        for filter in entry["filters"].as_array_mut().unwrap() {
            if filter["filterType"] == "PRICE_FILTER" {
                filter["tickSize"] = tick.into();
                filter["minPrice"] = minimum.into();
                filter["maxPrice"] = maximum.into();
            }
        }
        let raw = serde_json::to_vec(&v).unwrap();
        let dir = t.path().join(format!("tick-{decimals}-{atoms}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("instruments.json");
        std::fs::write(&path, &raw).unwrap();
        let config = mkconfig("BTCUSDC", &path, &dir.join("run"));
        config.validate().unwrap();
        instrument::validate(&config.binding, &raw).unwrap();
        let units = config.binding.contract.units();
        assert_eq!(
            (units.price_decimals, units.tick),
            (decimals, atoms),
            "{tick}"
        );
    }
}
