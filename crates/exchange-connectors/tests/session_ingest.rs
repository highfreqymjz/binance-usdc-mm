//! Synthetic public-ingest regressions; no network or account credentials.
use exchange_connectors::{execution::Binding, session::Session};
use mm_core::engine::{Config, Engine};
use serde_json::{Value, json};

fn setup() -> (tempfile::TempDir, Engine, Session) {
    let fixture: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(fixture["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
    let session = Session::new(binding, &engine, Default::default()).unwrap();
    (dir, engine, session)
}

fn snapshot(sequence: u64) -> Vec<u8> {
    serde_json::to_vec(&json!({
        "lastUpdateId":sequence,
        "bids":[["100.0","1.000"]],"asks":[["101.0","1.000"]]
    }))
    .unwrap()
}

fn mark() -> &'static [u8] {
    br#"{"e":"markPriceUpdate","s":"BTCUSDC","p":"100.5","i":"100.4","r":"0.0001","T":1000,"E":100}"#
}

#[test]
fn public_mark_and_following_facts_commit_without_invented_model_observation() {
    let (dir, mut engine, mut session) = setup();
    session.public(&mut engine, &snapshot(10), 10).unwrap();
    session.public(&mut engine, mark(), 11).unwrap();
    session.public(&mut engine, &snapshot(11), 12).unwrap();
    assert_eq!(
        engine.state().official_mark.as_ref().unwrap().price_atoms,
        1005
    );
    assert_eq!(engine.state().source_sequences["public_book"].0, 3);
    assert!(engine.state().continuous_state.is_none());
    assert!(engine.state().model_fault.is_none());
    let state = serde_json::to_value(engine.state()).unwrap();
    drop(engine);
    let resumed = Engine::resume(&dir.path().join("wal"), 1 << 20).unwrap();
    // Resume intentionally applies Restart and locks account safety. Canonical
    // market facts and their source cursor must nevertheless replay exactly.
    let recovered = serde_json::to_value(resumed.state()).unwrap();
    for field in ["book", "official_mark", "source_sequences", "ledger"] {
        assert_eq!(recovered[field], state[field], "replayed {field}");
    }
    assert!(resumed.state().halted.contains("reconciliation_required"));
}

#[test]
fn malformed_public_frame_invalidates_core_and_fresh_snapshot_recovers() {
    let (_dir, mut engine, mut session) = setup();
    session.public(&mut engine, &snapshot(10), 10).unwrap();
    assert!(engine.state().book.invalid.is_none());
    session.public(&mut engine, b"invalid JSON", 11).unwrap();
    assert!(engine.state().book.invalid.is_some());
    assert!(engine.state().health.is_none());
    session.public(&mut engine, &snapshot(20), 12).unwrap();
    assert!(engine.state().book.invalid.is_none());
    assert_eq!(engine.state().book.sequence, 20);
}

#[test]
fn rejected_core_frame_does_not_advance_session_and_retry_succeeds() {
    let (_dir, mut engine, mut session) = setup();
    session.public(&mut engine, &snapshot(10), 10).unwrap();
    let before_session = serde_json::to_value(&session).unwrap();
    let before_core = serde_json::to_value(engine.state()).unwrap();
    assert!(session.public(&mut engine, mark(), 9).is_err());
    assert_eq!(serde_json::to_value(&session).unwrap(), before_session);
    assert_eq!(serde_json::to_value(engine.state()).unwrap(), before_core);
    session.public(&mut engine, mark(), 11).unwrap();
    assert_eq!(engine.state().source_sequences["public_book"].0, 2);
}
