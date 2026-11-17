//! Core WAL byte budget: past the soft watermark the engine latches a halt and
//! refuses risk, while reconciliation and halt records keep a reserve.
use mm_core::engine::{Config, Engine};

const MAXIMUM: u64 = 64 * 1024;
const SOFT: u64 = 24 * 1024;
const RESERVED: u64 = 8 * 1024;

fn config() -> Config {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/binance-core-config.json"
    ))
    .unwrap();
    let mut config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    // The byte arithmetic below was laid out on this record size, and on a
    // genesis record without the example's fee schedule.
    config.safety_policy.health_ttl_ms = 1000;
    config.contract.fee_schedule = None;
    config
}

#[test]
fn reserves_without_budget_or_out_of_order_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::create(&dir.path().join("core.wal"), config(), 1_000_000).unwrap();
    assert!(engine.set_journal_reserves(SOFT, RESERVED).is_err());
    engine.set_journal_maximum_bytes(MAXIMUM).unwrap();
    assert!(engine.set_journal_reserves(RESERVED, SOFT).is_err());
    assert!(engine.set_journal_reserves(MAXIMUM + 1, RESERVED).is_err());
    engine.set_journal_reserves(SOFT, RESERVED).unwrap();
    assert!(engine.set_journal_maximum_bytes(SOFT - 1).is_err());
}
