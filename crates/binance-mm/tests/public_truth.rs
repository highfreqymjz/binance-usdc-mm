use binance_mm::{
    book::{Book, LevelKnowledge},
    public_facts::{Disposition, PublicFacts},
};
use binance_protocol::{
    DepthDelta, DepthSnapshot, Units,
    market::{self, Exact, PublicEvent},
};
use serde_json::json;
fn book() -> Book {
    let mut book = Book::new(
        "TESTUSDC".into(),
        Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        },
    )
    .unwrap();
    book.snapshot(
        1,
        DepthSnapshot {
            last_update_id: 10,
            bids: vec![["99".into(), "5".into()], ["98".into(), "5".into()]],
            asks: vec![["101".into(), "5".into()], ["102".into(), "5".into()]],
        },
    )
    .unwrap();
    book.apply(1, &delta(9, 10, 8)).unwrap();
    book
}
fn delta(first: u64, u: u64, pu: u64) -> DepthDelta {
    DepthDelta {
        e: "depthUpdate".into(),
        s: "TESTUSDC".into(),
        first,
        u,
        pu,
        event_ms: u,
        transaction_ms: u,
        b: vec![],
        a: vec![],
    }
}
fn trade(id: u64) -> serde_json::Value {
    json!({"e":"aggTrade","s":"TESTUSDC","a":id,"f":id*2,"l":id*2+1,"p":"99.000","q":"1.23456789","nq":"0.12345678","m":true,"E":100,"T":99})
}
fn ticker() -> serde_json::Value {
    json!({"e":"bookTicker","s":"TESTUSDC","u":20,"b":"99","B":"5","a":"101","A":"5","E":102,"T":101})
}
fn mark() -> serde_json::Value {
    json!({"e":"markPriceUpdate","s":"TESTUSDC","p":"100.12345678","i":"100.23456789","P":"0","r":"-0.00001234","E":103,"T":99999})
}
fn decode(v: serde_json::Value, source: &str) -> PublicEvent {
    market::decode(v.to_string().as_bytes(), "TESTUSDC", source).unwrap()
}
#[test]
fn exact_market_fields_do_not_inherit_order_grid_and_funding_t_is_not_transaction_time() {
    assert_eq!(
        Exact::parse("1.23456789").unwrap(),
        Exact {
            atoms: 123456789,
            scale: 8
        }
    );
    assert_eq!(
        Exact::parse("1.20e-2").unwrap(),
        Exact {
            atoms: 12,
            scale: 3
        }
    );
    assert_eq!(Exact::parse("1.000").unwrap(), Exact { atoms: 1, scale: 0 });
    for raw in ["NaN", "1.0000000000000000001", "-", "1e9999"] {
        assert!(Exact::parse(raw).is_err());
    }
    let PublicEvent::Mark(m) = decode(mark(), "market") else {
        panic!()
    };
    assert_eq!(m.next_funding_ms, 99999);
    assert_eq!(m.event_ms, 103);
    assert_eq!(m.price.scale, 8);
    assert!(m.funding_rate.atoms < 0);
    let mut bad = trade(1);
    bad["nq"] = json!("2");
    assert!(market::decode(bad.to_string().as_bytes(), "TESTUSDC", "market").is_err());
    assert!(market::decode(trade(1).to_string().as_bytes(), "TESTUSDC", "public").is_err());
}
#[test]
fn duplicates_missing_nq_and_evicted_ids_never_double_count_or_invent_normal_flow() {
    let mut f = PublicFacts::new(1).unwrap();
    let a = decode(trade(1), "market");
    assert_eq!(f.observe(&a).unwrap(), Disposition::Accepted);
    assert_eq!(f.observe(&a).unwrap(), Disposition::Duplicate);
    let before = serde_json::to_vec(&f).unwrap();
    let mut conflict = trade(1);
    conflict["q"] = json!("3");
    assert!(f.observe(&decode(conflict, "market")).is_err());
    assert_eq!(before, serde_json::to_vec(&f).unwrap());
    let mut missing = trade(2);
    missing.as_object_mut().unwrap().remove("nq");
    f.observe(&decode(missing, "market")).unwrap();
    assert_eq!(f.missing_normal_quantity, 1);
    assert_eq!(
        f.identified_normal_quantity,
        Exact {
            atoms: 12345678,
            scale: 8
        }
    );
    assert_eq!(f.observe(&a).unwrap(), Disposition::OldUnverified);
    assert_eq!(f.accepted_trades, 2);
    assert_eq!(f.trades.len(), 1);
}
#[test]
fn known_islands_cannot_prove_exit_depth_through_unknown_gaps() {
    let mut b = book();
    let mut d = delta(11, 11, 10);
    d.b = vec![["90".into(), "99999".into()]];
    b.apply(1, &d).unwrap();
    assert_eq!(
        b.knowledge(1, 90).unwrap(),
        LevelKnowledge::KnownPositive(99999)
    );
    assert_eq!(b.knowledge(1, 95).unwrap(), LevelKnowledge::Unknown);
    assert_eq!(b.knowledge(1, 100).unwrap(), LevelKnowledge::KnownZero);
    let sweep = b.observed_sweep(1, 11).unwrap();
    assert_eq!(sweep.covered, 10);
    assert_eq!(sweep.uncovered, 1);
    assert_eq!(sweep.notional_product_atoms, 985);
    assert_eq!(sweep.levels, vec![(99, 5), (98, 5)]);
    b.invalidate();
    assert_eq!(b.observed_sweep(1, 1).unwrap().uncovered, 1);
}
#[test]
fn cross_stream_delivery_permutations_preserve_independent_book_and_private_fills() {
    use binance_mm::{
        ledger::Trade,
        runtime::{Config, Event, State},
    };
    let config: Config =
        serde_json::from_str(include_str!("../../../examples/lifecycle-config.json")).unwrap();
    let events = [
        decode(trade(1), "market"),
        decode(ticker(), "public"),
        decode(mark(), "market"),
    ];
    let mut baseline = None;
    for order in [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ] {
        for private_at in 0..=3 {
            let b = book();
            let before = serde_json::to_vec(&b).unwrap();
            let mut facts = PublicFacts::new(8).unwrap();
            let mut state = State::new(config.clone()).unwrap();
            state
                .apply(&Event::Prepare {
                    client_id: "own".into(),
                    side: 1,
                    total: 5,
                    rule_version: 1,
                })
                .unwrap();
            for i in 0..=3 {
                if i == private_at {
                    state
                        .apply(&Event::Trade {
                            client_id: "own".into(),
                            trade: Trade {
                                symbol: "TESTUSDC".into(),
                                id: 7,
                                side: 1,
                                quantity: 2,
                                price: 99,
                                fee: Some(0),
                            },
                        })
                        .unwrap();
                }
                if i < 3 {
                    facts.observe(&events[order[i]]).unwrap();
                }
            }
            assert_eq!(before, serde_json::to_vec(&b).unwrap());
            assert_eq!(state.ledger.position, 2);
            assert!(facts.ticker_ahead_of(&b));
            let result = (
                facts.digest(&b).unwrap(),
                serde_json::to_vec(&state.ledger).unwrap(),
            );
            if let Some(expected) = &baseline {
                assert_eq!(&result, expected);
            } else {
                baseline = Some(result);
            }
        }
    }
}
#[test]
fn snapshot_races_and_missing_depth_cannot_create_valid_epoch() {
    for snapshot_id in 10..15 {
        for split in 0..6 {
            let mut b = Book::new(
                "TESTUSDC".into(),
                Units {
                    price_decimals: 0,
                    quantity_decimals: 0,
                    tick: 1,
                    lot: 1,
                },
            )
            .unwrap();
            let ds: Vec<_> = (10..16).map(|u| delta(u - 1, u, u - 1)).collect();
            let mut buffered = ds[..split].to_vec();
            b.snapshot(
                1,
                DepthSnapshot {
                    last_update_id: snapshot_id,
                    bids: vec![["99".into(), "5".into()]],
                    asks: vec![["101".into(), "5".into()]],
                },
            )
            .unwrap();
            buffered.extend_from_slice(&ds[split..]);
            for d in &buffered {
                b.apply(1, d).unwrap();
            }
            assert!(b.tradable());
            assert_eq!(b.last, 15);
        }
    }
    for missing in 11..15 {
        let mut b = book();
        for u in 11..16 {
            if u != missing && b.apply(1, &delta(u - 1, u, u - 1)).is_err() {
                break;
            }
        }
        assert!(!b.ready);
        assert!(b.apply(1, &delta(10, 11, 10)).is_err());
    }
}

fn capture_records() -> Vec<serde_json::Value> {
    let mut config: binance_mm::capture::CaptureConfig =
        serde_json::from_str(include_str!("../../../examples/capture.json")).unwrap();
    config.symbol = "TESTUSDC".into();
    let metadata = json!({"symbols":[{"symbol":"TESTUSDC","status":"TRADING","contractType":"PERPETUAL","baseAsset":"TEST","quoteAsset":"USDC","marginAsset":"USDC","underlyingType":"COIN","timeInForce":["GTX"],"filters":[{"filterType":"PRICE_FILTER","minPrice":"1","maxPrice":"100000","tickSize":"1"},{"filterType":"LOT_SIZE","minQty":"1","maxQty":"100","stepSize":"1"},{"filterType":"MIN_NOTIONAL","notional":"1"}]}]});
    let mut records = vec![
        json!({"kind":"capture_start","schema":2,"public_schema":1,"run_id":"synthetic","config":config}),
        json!({"kind":"epoch_start","epoch":1}),
        json!({"kind":"metadata","epoch":1,"raw":metadata.to_string()}),
    ];
    let mut facts = PublicFacts::new(config.public_dedup_capacity.unwrap()).unwrap();
    let mut b = Book::new(
        "TESTUSDC".into(),
        Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        },
    )
    .unwrap();
    b.set_level_capacity(config.maximum_book_levels.unwrap())
        .unwrap();
    for (i, (source, raw)) in [
        ("public", serde_json::to_value(delta(9, 11, 8)).unwrap()),
        ("market", trade(1)),
        ("public", ticker()),
        ("market", mark()),
    ]
    .into_iter()
    .enumerate()
    {
        let event = decode(raw.clone(), source);
        let disposition = facts.observe(&event).unwrap();
        let receive = (i as u64 + 1) * 10;
        records.push(json!({"kind":"frame","epoch":1,"sequence":i+1,"source":source,"receive_ns":receive,"raw":raw.to_string()}));
        records.push(json!({"kind":"canonical","epoch":1,"sequence":i+1,"event":event,"disposition":disposition,"receive_ns":receive,"apply_ns":receive+1}));
        if i == 0 {
            let snapshot = DepthSnapshot {
                last_update_id: 10,
                bids: vec![["99".into(), "5".into()]],
                asks: vec![["101".into(), "5".into()]],
            };
            records.push(json!({"kind":"snapshot","epoch":1,"receive_ns":12,"raw":serde_json::to_string(&snapshot).unwrap()}));
            b.snapshot(1, snapshot).unwrap();
            b.apply(1, &delta(9, 11, 8)).unwrap();
            records.push(json!({"kind":"snapshot_commit","epoch":1,"apply_ns":13,"generation":b.generation,"last":b.last,"ready":b.ready}));
        }
    }
    let hash = facts.digest(&b).unwrap();
    records.push(json!({"kind":"facts_seal","epoch":1,"hash":hash}));
    records.push(json!({"kind":"capture_end","stats":{"epochs":1,"frames":4,"applied_depth":1,"ready":true,"canonical_hash":hash}}));
    records
}
fn write_records(path: &std::path::Path, records: &[serde_json::Value]) {
    let mut j = binance_mm::journal::Journal::create(path, 100000).unwrap();
    for r in records {
        j.append(r).unwrap();
    }
}
#[test]
fn canonical_capture_replay_is_deterministic_and_checks_raw_to_commit_and_snapshot_time() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("valid");
    let records = capture_records();
    write_records(&path, &records);
    let one = binance_mm::capture::replay(&path, 100000).unwrap();
    let two = binance_mm::capture::replay(&path, 100000).unwrap();
    assert_eq!(
        serde_json::to_vec(&one).unwrap(),
        serde_json::to_vec(&two).unwrap()
    );
    assert_eq!(one.canonical_hash.len(), 64);
    for failure in 0..5 {
        let mut bad = records.clone();
        match failure {
            0 => bad[4]["apply_ns"] = json!(9),
            1 => bad[4]["event"]["value"]["u"] = json!(100),
            2 => bad[6]["apply_ns"] = json!(11),
            3 => {
                bad.remove(4);
            }
            _ => {
                let last = bad.len() - 2;
                bad[last]["hash"] = json!("0".repeat(64));
            }
        }
        let path = d.path().join(format!("bad-{failure}"));
        write_records(&path, &bad);
        assert!(
            binance_mm::capture::replay(&path, 100000).is_err(),
            "failure={failure}"
        );
    }
}

#[test]
fn memory_exhaustion_fails_closed_instead_of_truncating_known_book() {
    let mut b = Book::new(
        "TESTUSDC".into(),
        Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        },
    )
    .unwrap();
    b.set_level_capacity(2).unwrap();
    b.snapshot(
        1,
        DepthSnapshot {
            last_update_id: 10,
            bids: vec![["99".into(), "5".into()]],
            asks: vec![["101".into(), "5".into()]],
        },
    )
    .unwrap();
    b.apply(1, &delta(9, 10, 8)).unwrap();
    let generation = b.generation;
    let mut d = delta(11, 11, 10);
    d.b = vec![["98".into(), "5".into()]];
    assert!(b.apply(1, &d).is_err());
    assert!(!b.ready);
    assert_eq!(b.generation, generation);
    assert!(!b.bids.contains_key(&98));
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("quota");
    let recorder =
        binance_mm::recording::Recorder::create_with_byte_budget(&path, 10, 10000, 8).unwrap();
    assert!(
        recorder
            .append(json!({"raw":"exceeds-byte-budget"}))
            .unwrap_err()
            .contains("byte budget")
    );
    recorder.finish().unwrap();
    assert_eq!(
        binance_mm::journal::Journal::reader(&path, 10000)
            .unwrap()
            .count(),
        0
    );
    let unfinished = directory.path().join("unfinished");
    let recorder =
        binance_mm::recording::Recorder::create_with_byte_budget(&unfinished, 10, 10000, 10000)
            .unwrap();
    recorder.append(json!({"raw":"unsealed-evidence"})).unwrap();
    drop(recorder);
    // Drop has joined the worker and released its exclusive writer fence.
    let (_writer, records) = binance_mm::journal::Journal::resume(&unfinished, 10000).unwrap();
    assert_eq!(records.len(), 1);
    assert!(binance_mm::capture::replay(&unfinished, 10000).is_err());
}

#[test]
fn archive_round_trip_checks_both_hashes_and_never_deletes_source() {
    use binance_mm::{archive, journal::Journal};
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("source.wal");
    let compressed = directory.path().join("source.wal.zst");
    let manifest = directory.path().join("manifest.json");
    let records = capture_records();
    write_records(&source, &records);
    let original = std::fs::read(&source).unwrap();
    let zstd = std::path::Path::new("zstd");
    let lock = std::fs::File::open(&source).unwrap();
    lock.try_lock().unwrap();
    assert!(archive::seal(&source, &compressed, &manifest, zstd, 100000).is_err());
    drop(lock);
    let result = archive::seal(&source, &compressed, &manifest, zstd, 100000).unwrap();
    assert_eq!(result.source_bytes, original.len() as u64);
    assert_eq!(
        archive::verify(&compressed, &manifest, zstd)
            .unwrap()
            .source_sha256,
        result.source_sha256
    );
    assert_eq!(
        Journal::reader(&source, 100000).unwrap().count(),
        records.len()
    );
    assert!(archive::seal(&source, &compressed, &manifest, zstd, 100000).is_err());
    assert_eq!(std::fs::read(&source).unwrap(), original);
    let original_manifest = std::fs::read(&manifest).unwrap();
    let mut edited: serde_json::Value = serde_json::from_slice(&original_manifest).unwrap();
    edited["canonical_hash"] = json!("0".repeat(64));
    std::fs::write(&manifest, serde_json::to_vec(&edited).unwrap()).unwrap();
    assert!(archive::verify(&compressed, &manifest, zstd).is_err());
    std::fs::write(&manifest, original_manifest).unwrap();
    let mut corrupt = std::fs::read(&compressed).unwrap();
    let last = corrupt.len() - 1;
    corrupt[last] ^= 1;
    std::fs::write(&compressed, corrupt).unwrap();
    assert!(archive::verify(&compressed, &manifest, zstd).is_err());
    assert_eq!(std::fs::read(&source).unwrap(), original);
}
