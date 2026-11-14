//! `evidence-report`: offline, read-only data-quality report of an evidence
//! WAL (in place, sealed segments and `archive/`). The WALs here are built
//! in the test with the journal writer; the frames are shaped like the
//! service's own evidence records (`Initialize`, `Input`, `Fault`,
//! `Stopped`) and like the venue messages in `tests/fixtures/binance and archive/kraken/protocol`,
//! with values chosen by the test. Nothing here is live data.
use exchange_connectors::{Venue, evidence_report};
use mm_core::journal::Journal;
use serde_json::{Value, json};
use std::{path::Path, process::Command};

const MS: u64 = 1_000_000;

struct Wal {
    journal: Journal,
    venue: &'static str,
    symbol: &'static str,
}
impl Wal {
    fn new(dir: &Path, venue: &'static str, symbol: &'static str, segment: Option<u64>) -> Self {
        let mut journal = Journal::create(&dir.join("evidence.wal"), 1 << 16).unwrap();
        journal.set_segment_bytes(segment).unwrap();
        journal
            .append(&json!({"Initialize": {"binding_hash": "00"}}))
            .unwrap();
        Self {
            journal,
            venue,
            symbol,
        }
    }
    fn input(&mut self, connection: u32, ns: u64, kind: &str, payload: Value, raw: Option<Value>) {
        self.journal
            .append(&json!({"Input": {
                "venue": self.venue, "environment": "live", "symbol": self.symbol,
                "connection": connection, "receive_ns": ns, "kind": kind,
                "payload": if raw.is_some() { Value::Null } else { payload },
                "raw": raw.map(|r| r.to_string()),
            }}))
            .unwrap();
    }
    fn public(&mut self, connection: u32, ns: u64, raw: Value) {
        self.input(connection, ns, "public", Value::Null, Some(raw));
    }
    fn other(&mut self, payload: Value) {
        self.journal.append(&payload).unwrap();
    }
}

fn report(wal: &Path, venue: Venue, symbol: &str) -> Value {
    let r = evidence_report::run(&evidence_report::Options {
        wal: wal.to_path_buf(),
        venue,
        symbol: symbol.into(),
        maximum_record_bytes: 1 << 16,
    })
    .unwrap();
    serde_json::to_value(r).unwrap()
}

fn kraken_book(seq: u64, ts: u64) -> Value {
    json!({"feed":"book","product_id":"PF_XBTUSD","side":"sell","seq":seq,"price":100.5,"qty":1.0,"timestamp":ts})
}

/// Two connections, a book sequence gap, a disconnect, a fault and a clean
/// stop, with sealed segments moved to `archive/`.
fn kraken_wal(dir: &Path) -> std::path::PathBuf {
    let mut w = Wal::new(dir, "binance", "PF_XBTUSD", Some(700));
    let t0 = 1_794_446_380_000u64; // exchange ms
    w.input(
        0,
        MS,
        "public_heartbeat",
        json!({"event":"subscribed","feed":"book","product_ids":["PF_XBTUSD"]}),
        None,
    );
    w.public(
        0,
        2 * MS,
        json!({"feed":"book_snapshot","product_id":"PF_XBTUSD","timestamp":t0,"seq":10,"bids":[],"asks":[]}),
    );
    // Exchange time runs 1 ms per frame; receive lags it by 5, 5, 7, 5 ms.
    w.public(0, 3 * MS, kraken_book(11, t0 + 1 - 2 + 5 - 5)); // offset as the snapshot
    w.public(0, 4 * MS, kraken_book(12, t0 + 2));
    w.public(0, 7 * MS, kraken_book(14, t0 + 3)); // 13 missing
    w.public(
        0,
        8 * MS,
        json!({"feed":"trade","product_id":"PF_XBTUSD","side":"buy","seq":5,"price":100.5,"qty":1.0,"time":t0+6}),
    );
    w.public(
        0,
        1_500 * MS,
        json!({"feed":"ticker","product_id":"PF_XBTUSD","time":t0+1498,"markPrice":100.4,"index":100.3,"bid":100.0,"ask":101.0}),
    );
    w.input(
        0,
        1_600 * MS,
        "disconnect",
        json!({"reason":"websocket closed"}),
        None,
    );
    w.public(
        1,
        1_700 * MS,
        json!({"feed":"book_snapshot","product_id":"PF_XBTUSD","timestamp":t0+1698,"seq":100,"bids":[],"asks":[]}),
    );
    w.public(1, 1_701 * MS, kraken_book(101, t0 + 1699));
    w.other(json!({"Fault": {"private": false, "reason": "public overload"}}));
    w.input(
        1,
        1_702 * MS,
        "public_heartbeat",
        json!({"alive": true}),
        None,
    );
    w.other(json!({"Stopped": {"clean": true}}));
    let archived = w.journal.archive_sealed(1).unwrap();
    assert!(!archived.is_empty(), "test needs archived segments");
    dir.join("evidence.wal")
}

#[test]
fn a_kraken_wal_reports_counts_gaps_connections_silence_and_faults() {
    let t = tempfile::tempdir().unwrap();
    let wal = kraken_wal(t.path());
    let r = report(&wal, Venue::Binance, "PF_XBTUSD");
    assert_eq!(r["chain"]["verified"], true, "{}", r["chain"]);
    assert_eq!(r["chain"]["complete"], true);
    assert_eq!(r["chain"]["records"], 14);
    assert_eq!(r["chain"]["last_sequence"], 14);
    assert!(
        r["files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["location"] == "archive")
    );
    assert_eq!(r["records"]["total"], 14);
    assert_eq!(r["records"]["by_variant"]["Input"], 11);
    assert_eq!(r["records"]["by_variant"]["Fault"], 1);
    assert_eq!(r["records"]["by_source"]["public"], 8);
    assert_eq!(r["records"]["by_source"]["disconnect"], 1);
    assert_eq!(r["records"]["by_type"]["book"], 4);
    assert_eq!(r["records"]["by_type"]["book_snapshot"], 2);
    // Book continuity: one gap (13), found at the frame carrying 14.
    assert_eq!(r["book"]["snapshots"], 2);
    assert_eq!(r["book"]["deltas"], 4);
    assert_eq!(r["book"]["gaps"], 1);
    let gap = &r["book"]["gap_list"][0];
    assert_eq!(gap["expected"], 13);
    assert_eq!(gap["got"], 14);
    assert_eq!(gap["wal_sequence"], 6);
    // Connections: two sessions, one disconnect with its reason.
    assert_eq!(r["connections"]["sessions"], 2);
    assert_eq!(r["connections"]["disconnects"], 1);
    assert_eq!(
        r["connections"]["disconnect_reasons"]["websocket closed"],
        1
    );
    // Silence: the longest book gap is the 1 693 ms around the reconnect.
    let book = &r["categories"]["book"];
    assert_eq!(book["messages"], 6);
    assert_eq!(book["longest_silence_ms"], 1693.0);
    assert_eq!(r["categories"]["trade"]["messages"], 1);
    assert_eq!(r["categories"]["mark"]["messages"], 1);
    assert_eq!(r["categories"]["reference"]["messages"], 1);
    assert_eq!(r["categories"]["top_of_book"]["messages"], 0);
    // Receive clock is monotonic.
    assert_eq!(r["receive_clock"]["monotonic"], true);
    // Exchange timestamps on 8 frames.
    assert_eq!(r["exchange_time"]["frames"], 8);
    assert_eq!(r["faults"]["count"], 1);
    assert_eq!(r["faults"]["by_reason"]["public overload"], 1);
    assert_eq!(r["stops"][0]["clean"], true);
    let summary = r["summary"].as_array().unwrap();
    assert!(summary.iter().any(|l| l.as_str().unwrap().contains("gap")));
}

#[test]
fn exchange_minus_receive_is_reported_against_its_floor() {
    let t = tempfile::tempdir().unwrap();
    let mut w = Wal::new(t.path(), "binance", "PF_XBTUSD", None);
    let t0 = 1_000_000u64;
    w.public(
        0,
        1_000 * MS,
        json!({"feed":"book_snapshot","product_id":"PF_XBTUSD","timestamp":t0,"seq":1,"bids":[],"asks":[]}),
    );
    // Latencies relative to the fastest frame: 0, 0, 3, 10 ms.
    for (i, extra) in [0u64, 3, 10].iter().enumerate() {
        let i = i as u64 + 2;
        w.public(
            0,
            (1_000 + i * 10 + extra) * MS,
            kraken_book(i, t0 + i * 10),
        );
    }
    drop(w);
    let r = report(&t.path().join("evidence.wal"), Venue::Binance, "PF_XBTUSD");
    let lag = &r["exchange_time"]["latency_above_floor_ms"];
    assert_eq!(r["exchange_time"]["frames"], 4);
    assert_eq!(lag["p50"], 0.0);
    assert_eq!(lag["max"], 10.0);
}

#[test]
fn a_binance_wal_checks_the_snapshot_bridge_and_parent_ids() {
    let t = tempfile::tempdir().unwrap();
    let mut w = Wal::new(t.path(), "binance", "BTCUSDC", None);
    let depth = |first: u64, last: u64, parent: u64, e: u64| json!({"stream":"btcusdc@depth@100ms","data":{"e":"depthUpdate","E":e,"T":e,"s":"BTCUSDC","U":first,"u":last,"pu":parent,"b":[],"a":[]}});
    w.public(
        0,
        MS,
        json!({"lastUpdateId":100,"E":5000,"T":5000,"bids":[],"asks":[]}),
    );
    w.public(0, 2 * MS, depth(95, 99, 94, 5001)); // older than the snapshot: dropped
    w.public(0, 3 * MS, depth(98, 102, 97, 5002)); // bridges 100
    w.public(0, 4 * MS, depth(103, 105, 102, 5003));
    w.public(0, 5 * MS, depth(108, 110, 107, 5004)); // parent 105 expected
    w.public(
        0,
        6 * MS,
        json!({"stream":"btcusdc@aggTrade","data":{"e":"aggTrade","E":5005,"s":"BTCUSDC","a":1,"p":"1.0","q":"1","f":1,"l":1,"T":5005,"m":true}}),
    );
    w.public(
        0,
        7 * MS,
        json!({"stream":"btcusdc@markPrice@1s","data":{"e":"markPriceUpdate","E":5006,"s":"BTCUSDC","p":"1.0","i":"1.0","P":"1.0","r":"0","T":0}}),
    );
    w.public(
        0,
        8 * MS,
        json!({"stream":"btcusdc@bookTicker","data":{"e":"bookTicker","u":400,"E":5007,"T":5007,"s":"BTCUSDC","b":"1.0","B":"1","a":"1.1","A":"1"}}),
    );
    drop(w);
    let r = report(&t.path().join("evidence.wal"), Venue::Binance, "BTCUSDC");
    assert_eq!(r["book"]["snapshots"], 1);
    assert_eq!(r["book"]["stale_dropped"], 1);
    assert_eq!(r["book"]["bridge_failures"], 0);
    assert_eq!(r["book"]["gaps"], 1);
    assert_eq!(r["book"]["gap_list"][0]["expected"], 105);
    assert_eq!(r["book"]["gap_list"][0]["got"], 107);
    assert_eq!(r["records"]["by_type"]["depthUpdate"], 4);
    assert_eq!(r["records"]["by_type"]["snapshot"], 1);
    assert_eq!(r["categories"]["top_of_book"]["messages"], 1);
    assert_eq!(r["categories"]["trade"]["messages"], 1);
    assert_eq!(r["categories"]["mark"]["messages"], 1);
    assert_eq!(r["categories"]["reference"]["messages"], 1);
    assert_eq!(r["exchange_time"]["frames"], 8);
}

#[test]
fn a_bridge_that_does_not_cover_the_snapshot_is_counted() {
    let t = tempfile::tempdir().unwrap();
    let mut w = Wal::new(t.path(), "binance", "BTCUSDC", None);
    w.public(
        0,
        MS,
        json!({"lastUpdateId":100,"E":5000,"T":5000,"bids":[],"asks":[]}),
    );
    w.public(
        0,
        2 * MS,
        json!({"stream":"btcusdc@depth@100ms","data":{"e":"depthUpdate","E":5001,"s":"BTCUSDC","U":105,"u":110,"pu":104,"b":[],"a":[]}}),
    );
    drop(w);
    let r = report(&t.path().join("evidence.wal"), Venue::Binance, "BTCUSDC");
    assert_eq!(r["book"]["bridge_failures"], 1);
}

#[test]
fn a_receive_clock_that_runs_backwards_is_flagged() {
    let t = tempfile::tempdir().unwrap();
    let mut w = Wal::new(t.path(), "binance", "PF_XBTUSD", None);
    w.input(0, 10 * MS, "public_heartbeat", json!({"alive": true}), None);
    w.input(0, 5 * MS, "public_heartbeat", json!({"alive": true}), None);
    w.input(0, 5 * MS, "public_heartbeat", json!({"alive": true}), None);
    drop(w);
    let r = report(&t.path().join("evidence.wal"), Venue::Binance, "PF_XBTUSD");
    assert_eq!(r["receive_clock"]["monotonic"], false);
    assert_eq!(r["receive_clock"]["decreases"], 1);
    assert_eq!(r["receive_clock"]["equal"], 1);
    assert_eq!(r["receive_clock"]["first_decreases"][0]["wal_sequence"], 3);
}

fn archived(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut v: Vec<_> = std::fs::read_dir(dir.join("archive"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    v.sort();
    v
}

#[test]
fn damage_in_an_archived_segment_fails_the_chain() {
    let t = tempfile::tempdir().unwrap();
    let wal = kraken_wal(t.path());
    let victim = archived(t.path())[0].clone();
    let mut bytes = std::fs::read(&victim).unwrap();
    let last = bytes.len() - 40;
    bytes[last] ^= 1;
    std::fs::write(&victim, bytes).unwrap();
    let r = report(&wal, Venue::Binance, "PF_XBTUSD");
    assert_eq!(r["chain"]["verified"], false);
    assert!(
        r["chain"]["error"].as_str().unwrap().contains("checksum"),
        "{}",
        r["chain"]
    );
}

#[test]
fn deleted_or_compressed_archive_segments_are_named_not_hidden() {
    let t = tempfile::tempdir().unwrap();
    let wal = kraken_wal(t.path());
    let files = archived(t.path());
    assert!(files.len() >= 2, "{files:?}");
    std::fs::remove_file(&files[0]).unwrap();
    let mut gz = files[1].clone().into_os_string();
    gz.push(".gz");
    std::fs::rename(&files[1], &gz).unwrap();
    let r = report(&wal, Venue::Binance, "PF_XBTUSD");
    // What is readable still verifies; the report says what it could not read.
    assert_eq!(r["chain"]["verified"], true, "{}", r["chain"]);
    assert_eq!(r["chain"]["complete"], false);
    assert_eq!(r["missing_segments"].as_array().unwrap().len(), 2);
    let not_read = r["not_read"].as_array().unwrap();
    assert!(
        not_read
            .iter()
            .any(|p| p.as_str().unwrap().ends_with(".gz"))
    );
    assert!(r["records"]["total"].as_u64().unwrap() < 14);
}

fn cli(wal: &Path, venue: &str, symbol: &str) -> (bool, Value, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_exchange-connectors"))
        .args(["--venue", venue, "--symbol", symbol, "evidence-report"])
        .args(["--wal", wal.to_str().unwrap()])
        .env_clear()
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let json = stdout
        .lines()
        .next()
        .map(|l| serde_json::from_str(l).unwrap())
        .unwrap_or(Value::Null);
    (
        out.status.success(),
        json,
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn the_cli_is_read_only_and_refuses_a_foreign_wal_or_a_broken_chain() {
    let t = tempfile::tempdir().unwrap();
    let wal = kraken_wal(t.path());
    let before: Vec<_> = archived(t.path())
        .into_iter()
        .chain([wal.clone()])
        .map(|p| {
            (
                std::fs::read(&p).unwrap(),
                std::fs::metadata(&p).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let (ok, r, err) = cli(&wal, "binance", "PF_XBTUSD");
    assert!(ok, "{err}");
    assert_eq!(r["records"]["total"], 14);
    // The human summary goes to stderr as well.
    assert!(err.contains("records"), "{err}");
    let after: Vec<_> = archived(t.path())
        .into_iter()
        .chain([wal.clone()])
        .map(|p| {
            (
                std::fs::read(&p).unwrap(),
                std::fs::metadata(&p).unwrap().modified().unwrap(),
            )
        })
        .collect();
    assert_eq!(before, after);
    let (ok, _, err) = cli(&wal, "binance", "PF_ETHUSD");
    assert!(!ok);
    assert!(err.contains("identity"), "{err}");
    let victim = archived(t.path())[0].clone();
    let mut bytes = std::fs::read(&victim).unwrap();
    let last = bytes.len() - 40;
    bytes[last] ^= 1;
    std::fs::write(&victim, bytes).unwrap();
    let (ok, r, _) = cli(&wal, "binance", "PF_XBTUSD");
    assert!(!ok);
    assert_eq!(r["chain"]["verified"], false);
}

#[test]
fn a_torn_final_frame_is_reported_but_one_inside_a_sealed_segment_is_damage() {
    let t = tempfile::tempdir().unwrap();
    let wal = kraken_wal(t.path());
    // The newest in-place file holds the chain head.
    let mut in_place: Vec<_> = std::fs::read_dir(t.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.to_string_lossy().contains("evidence.wal.seg"))
        .collect();
    in_place.sort();
    let last = in_place.last().unwrap().clone();
    let len = std::fs::metadata(&last).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&last)
        .unwrap()
        .set_len(len - 10)
        .unwrap();
    let r = report(&wal, Venue::Binance, "PF_XBTUSD");
    assert_eq!(r["chain"]["verified"], true, "{}", r["chain"]);
    assert!(r["chain"]["torn_tail"]["bytes"].as_u64().unwrap() > 10);
    assert_eq!(r["chain"]["records"], 13);
    // The same cut in a sealed segment is not an unfinished write.
    let sealed = archived(t.path())[0].clone();
    let len = std::fs::metadata(&sealed).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&sealed)
        .unwrap()
        .set_len(len - 10)
        .unwrap();
    let r = report(&wal, Venue::Binance, "PF_XBTUSD");
    assert_eq!(r["chain"]["verified"], false);
    assert!(
        r["chain"]["error"]
            .as_str()
            .unwrap()
            .contains("sealed segment"),
        "{}",
        r["chain"]
    );
}
