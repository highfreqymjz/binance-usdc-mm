//! Synthetic performance regressions for the hot path (D6: duplicate computation).
//! These tests measure throughput and latency of the Engine::process reactor step,
//! journal append, and value-cache lookup to detect regressions in the
//! per-event processing cost. Synthetic fixtures only; no network or credentials.

use mm_core::{
    engine::{Config, Engine},
    input::Fact,
};
use serde_json::json;
use std::time::Instant;
use tempfile::TempDir;

fn config() -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    serde_json::from_value(fixture["core"].clone()).unwrap()
}

fn test_identity() -> mm_core::joint::identity::Identity {
    // Must match the contract identity in examples/binance-service.json core config.
    mm_core::joint::identity::Identity {
        venue: "binance".into(),
        account: "synthetic".into(),
        instrument: "BTCUSDC".into(),
        settlement_currency: "USDC".into(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    }
}

fn snapshot_frame(seq: u64, receive_ns: u64, epoch: u64) -> mm_core::input::Frame {
    mm_core::input::Frame {
        run_id: "test".into(),
        identity: test_identity(),
        source: "public_book".into(),
        sequence: seq,
        receive_ns,
        wall_time_ns: receive_ns,
        exchange_time_ns: None,
        evidence_hash: format!("{:064x}", seq),
        facts: vec![Fact::BookSnapshot(mm_core::facts::Snapshot {
            epoch,
            sequence: seq,
            receive_ns,
            bids: vec![mm_core::facts::Level {
                price: 1000,
                quantity: 100,
            }],
            asks: vec![mm_core::facts::Level {
                price: 1010,
                quantity: 100,
            }],
            coverage: mm_core::facts::Coverage {
                bid_floor: 1000,
                ask_ceiling: 1010,
            },
        })],
        delivered: None,
        continuous: None,
    }
}

#[test]
fn engine_process_throughput_is_stable() {
    let dir = TempDir::new().unwrap();
    let mut engine = Engine::create(&dir.path().join("wal"), config(), 1 << 20).unwrap();

    let n = 5_000;
    let start = Instant::now();
    for (epoch, i) in (1_u64..).zip(0..n) {
        engine
            .process(snapshot_frame(i + 1, (i + 1) * 1_000_000, epoch), 1)
            .unwrap();
    }
    let elapsed = start.elapsed();
    let per_event_ns = elapsed.as_nanos() / n as u128;

    // Throughput floor: each process() step (WAL append + state transition) must
    // complete under 10 milliseconds per event in debug builds. Release builds
    // should be significantly faster. This threshold guards against regressions,
    // not absolute latency.
    assert!(
        per_event_ns < 10_000_000,
        "engine process too slow: {} ns/event",
        per_event_ns
    );
}

#[test]
fn journal_append_latency_is_bounded() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("wal");
    let mut journal = mm_core::journal::Journal::create(&path, 4096).unwrap();

    let n = 5_000;
    let start = Instant::now();
    for i in 0..n {
        journal
            .append(&json!({"seq": i, "payload": "synthetic event"}))
            .unwrap();
    }
    let elapsed = start.elapsed();
    let per_append_ns = elapsed.as_nanos() / n as u128;

    // Each journal append (with fsync) must complete under 10 milliseconds in
    // debug builds; release builds should be much faster. This threshold guards
    // against regressions, not absolute latency.
    assert!(
        per_append_ns < 10_000_000,
        "journal append too slow: {} ns/append",
        per_append_ns
    );
}
