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
    let examples = if venue == "binance" {
        "examples"
    } else {
        "archive/kraken/examples"
    };
    let example = root().join(examples).join(format!("{venue}-shadow.json"));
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
    let snapshot = root().join("archive/kraken/deploy/kraken-instruments.json");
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

#[test]
fn ticks_that_are_not_powers_of_ten_give_the_grid_the_service_checks() {
    // Synthetic variations of a live entry (no such contract is implied):
    // the tick sets the price decimals and is a whole number of atoms.
    let t = tempfile::tempdir().unwrap();
    let snapshot: serde_json::Value = serde_json::from_slice(
        &std::fs::read(root().join("archive/kraken/deploy/kraken-instruments.json")).unwrap(),
    )
    .unwrap();
    for (tick, decimals, atoms) in [
        (serde_json::json!(0.5), 1u8, 5i64),
        (serde_json::json!(25), 0, 25),
        (serde_json::json!(0.0025), 4, 25),
        (serde_json::json!("0.000005"), 6, 5),
    ] {
        let mut v = snapshot.clone();
        let entry = v["instruments"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|i| i["symbol"] == "PF_XBTUSD")
            .unwrap();
        entry["tickSize"] = tick.clone();
        let raw = serde_json::to_vec(&v).unwrap();
        let dir = t.path().join(format!("tick-{decimals}-{atoms}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("instruments.json");
        std::fs::write(&path, &raw).unwrap();
        let config = mkconfig("kraken", "PF_XBTUSD", &path, &dir.join("run"));
        config.validate().unwrap();
        instrument::validate(&config.binding, &raw).unwrap();
        let units = config.binding.contract.units();
        assert_eq!(
            (units.price_decimals, units.tick),
            (decimals, atoms),
            "{tick}"
        );
    }
    // Binance: a tick with trailing zeros and one that is not a power of ten.
    let info: serde_json::Value = serde_json::from_slice(
        &std::fs::read(
            root().join("crates/exchange-connectors/tests/fixtures/binance/exchangeInfo.json"),
        )
        .unwrap(),
    )
    .unwrap();
    for (tick, decimals, atoms) in [("0.10", 1u8, 1i64), ("0.50", 1, 5)] {
        let mut info = info.clone();
        let s = &mut info["symbols"][0];
        s["symbol"] = "BTCUSDC".into();
        s["pair"] = "BTCUSDC".into();
        s["quoteAsset"] = "USDC".into();
        s["marginAsset"] = "USDC".into();
        for f in s["filters"].as_array_mut().unwrap() {
            if f["filterType"] == "PRICE_FILTER" {
                f["tickSize"] = tick.into();
                f["minPrice"] = "0.50".into();
                f["maxPrice"] = "4529764.50".into();
            }
        }
        let dir = t.path().join(format!("binance-{tick}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("info.json");
        let raw = serde_json::to_vec(&info).unwrap();
        std::fs::write(&path, &raw).unwrap();
        let config = mkconfig("binance", "BTCUSDC", &path, &dir.join("run"));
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
