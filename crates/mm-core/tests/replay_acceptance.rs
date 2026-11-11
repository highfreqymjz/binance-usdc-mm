//! Deterministic decision-equivalent replay acceptance test.
//!
//! Replays a recorded sequence of canonical evidence frames through the Engine
//! WAL, resumes from that WAL, and verifies the resumed state is identical to
//! the live state. This is the Facts layer of decision-equivalent replay:
//! same initial state, same messages, same durable water-mark, same payload
//! identity must reproduce the same canonical Book/ledger/orders/commands.
use mm_core::{
    engine::{Config, Engine},
    input::{Fact, Frame},
    joint::controller::Identity,
};
use tempfile::TempDir;

fn config() -> Config {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    serde_json::from_value(fixture["core"].clone()).unwrap()
}

fn test_identity() -> Identity {
    Identity {
        venue: "binance".into(),
        account: "synthetic".into(),
        instrument: "BTCUSDC".into(),
        settlement_currency: "USDC".into(),
        rules_version: 1,
        model_version: 1,
        mandate_version: 1,
    }
}

fn book_snapshot_frame(seq: u64, epoch: u64, receive_ns: u64, bid: i64, ask: i64) -> Frame {
    let mid = (bid + ask) / 2;
    Frame {
        run_id: "replay-test".into(),
        identity: test_identity(),
        source: "public_book".into(),
        sequence: seq,
        receive_ns,
        wall_time_ns: receive_ns,
        exchange_time_ns: Some(receive_ns),
        evidence_hash: format!("{:064x}", seq),
        facts: vec![
            Fact::BookSnapshot(mm_core::facts::Snapshot {
                epoch,
                sequence: seq,
                receive_ns,
                bids: vec![mm_core::facts::Level { price: bid, quantity: 100 }],
                asks: vec![mm_core::facts::Level { price: ask, quantity: 100 }],
                coverage: mm_core::facts::Coverage {
                    bid_floor: bid,
                    ask_ceiling: ask,
                },
            }),
            Fact::OfficialMark(mm_core::facts::OfficialMark {
                price_atoms: mid,
                receive_ns,
            }),
            Fact::ReferencePrice(mm_core::facts::OfficialMark {
                price_atoms: mid,
                receive_ns,
            }),
        ],
        delivered: None,
        continuous: None,
    }
}

#[test]
fn wal_replay_reproduces_identical_canonical_state() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("wal");

    let live = {
        let mut engine = Engine::create(&path, config(), 1 << 20).unwrap();

        let mut epoch: u64 = 1;
        let mut receive_ns: u64 = 1_000_000_000;
        let mut seq: u64 = 1;
        for i in 0..50u64 {
            let i = i as i64;
            let frame = book_snapshot_frame(seq, epoch, receive_ns, 100_000 + i * 5, 100_010 + i * 5);
            engine.process(frame, seq).unwrap();
            epoch += 1;
            receive_ns += 500_000_000;
            seq += 1;
        }
        engine.state().clone()
    };

    // Resume from the same WAL: every Initialize/EvidenceFrame event is
    // re-applied in order; the result must be decision-equivalent.
    // Note: `State.sequence` counts WAL events, and resume applies an extra
    // `Restart` event, so it intentionally differs by one. Compare the
    // decision-relevant canonical state instead.
    let resumed = Engine::resume(&path, 1 << 20).unwrap();
    let again = resumed.state();

    assert_eq!(again.sequence, live.sequence + 1);
    assert_eq!(live.clock_ns, again.clock_ns);
    assert_eq!(live.ledger.position, again.ledger.position);
    assert_eq!(
        live.ledger.cash_product_atoms,
        again.ledger.cash_product_atoms
    );
    assert_eq!(live.book.epoch, again.book.epoch);
    assert_eq!(live.book.sequence, again.book.sequence);
    assert_eq!(live.book.bids, again.book.bids);
    assert_eq!(live.book.asks, again.book.asks);
    assert_eq!(
        live.official_mark.as_ref().unwrap().price_atoms,
        again.official_mark.as_ref().unwrap().price_atoms
    );
    assert_eq!(
        live.reference_price.as_ref().unwrap().price_atoms,
        again.reference_price.as_ref().unwrap().price_atoms
    );
    // Restart invalidates health permits; resumed state drops the health cache
    // and re-enters reconciliation_required. Book/ledger/orders survive.
    assert!(again.system_health.is_none());
    assert!(again.health.is_none());
    assert!(again.halted.contains("reconciliation_required"));
    // Orders lack PartialEq; compare via stable JSON.
    assert_eq!(
        serde_json::to_value(&live.orders).unwrap(),
        serde_json::to_value(&again.orders).unwrap()
    );
    assert_eq!(live.adapter_binding, again.adapter_binding);
    // Halted flags may gain reconciliation_required on restart; compare the
    // underlying non-restart additions.
    let mut live_halted = live.halted.clone();
    live_halted.insert("reconciliation_required".into());
    assert_eq!(live_halted, again.halted);
    assert_eq!(live.source_sequences, again.source_sequences);
    // Replay conserves lifetime fills: cumulative ledger cash equals the
    // deterministic self-financing bookkeeping of the same events.
    let live_mark = live.official_mark.as_ref().unwrap().price_atoms;
    let again_mark = again.official_mark.as_ref().unwrap().price_atoms;
    assert_eq!(live_mark, again_mark);
    let live_wealth = live.ledger.wealth(live_mark).unwrap();
    let again_wealth = again.ledger.wealth(again_mark).unwrap();
    assert_eq!(live_wealth, again_wealth);
}

#[test]
fn corrupted_wal_tail_is_rejected_not_repaired() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("wal");

    {
        let mut engine = Engine::create(&path, config(), 1 << 20).unwrap();
        engine
            .process(book_snapshot_frame(1, 1, 1_000_000_000, 100_000, 100_010), 1)
            .unwrap();
    }

    // Corrupt a payload byte in the middle of the journal file.
    let mut bytes = std::fs::read(&path).unwrap();
    let len = bytes.len();
    // Flip a byte well past the 8-byte magic header but before EOF.
    bytes[len / 2] ^= 0xFF;
    std::fs::write(&path, bytes).unwrap();

    // Resume must reject the corrupted chain rather than silently continuing.
    let msg = match Engine::resume(&path, 1 << 20) {
        Ok(_) => panic!("corrupted WAL resume unexpectedly succeeded"),
        Err(e) => e.to_string(),
    };
    assert!(
        msg.contains("checksum") || msg.contains("chain") || msg.contains("sequence"),
        "unexpected resume error: {msg}"
    );
}

#[test]
fn receive_time_is_preserved_across_replay() {
    let dir = TempDir::new().unwrap();
    let _path = dir.path().join("wal");

    // A fresh WAL with the same receive time preserves the clock; receive_ns
    // is never rewritten by a later now.
    let dir2 = TempDir::new().unwrap();
    let path2 = dir2.path().join("wal");
    {
        let mut engine = Engine::create(&path2, config(), 1 << 20).unwrap();
        engine
            .process(book_snapshot_frame(1, 1, 1_000_000_000, 100_000, 100_010), 1)
            .unwrap();
        assert_eq!(engine.state().clock_ns, 1_000_000_000);
    }
    let resumed = Engine::resume(&path2, 1 << 20).unwrap();
    assert_eq!(resumed.state().clock_ns, 1_000_000_000);
    let expected_hash = format!("{:064x}", 1u64);
    assert_eq!(
        resumed.state().source_sequences.get("public_book"),
        Some(&(1, expected_hash))
    );
}
