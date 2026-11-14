//! Real recorded public messages through the production session (T01).
//!
//! The fixtures are verbatim excerpts of `tools/market-census/record_l2.py`
//! recordings (Kraken Futures recorded on this machine, Binance USD-M on a
//! server; see `fixtures/recorded/SOURCES.md` and `archive/kraken/SOURCES.txt`). Every message is fed as the
//! raw bytes the venue sent to `Session::public_at` / `transport_at`, the
//! calls the daemon makes for a public stream record. The committed kernel
//! book is compared after every message with a deliberately naive rebuild
//! written here from the venue documentation alone: string prices parsed by
//! hand, a `BTreeMap`, and the documented sequence rules. No connector code
//! is shared with the rebuild.
use exchange_connectors::{execution::Binding, session::Session};
use mm_core::engine::{Config, Engine};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Bids and asks, ascending price.
type Ladders = (Vec<(i64, i64)>, Vec<(i64, i64)>);

const KRAKEN: &str = include_str!(
    "../../../archive/kraken/recorded/kf-20261113-01-r1794533385-PF_XMRUSD-excerpt.ndjson"
);
const BINANCE: &str =
    include_str!("fixtures/recorded/bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson");

fn setup(
    fixture: &str,
    symbol: &str,
    price_decimals: u8,
    quantity_decimals: u8,
) -> (tempfile::TempDir, Engine, Session) {
    let mut v: Value = serde_json::from_str(fixture).unwrap();
    for path in ["/binding/contract", "/core/contract"] {
        let c = v.pointer_mut(path).unwrap();
        c["identity"]["instrument"] = json!(symbol);
        c["limits"]["symbol"] = json!(symbol);
        c["limits"]["units"] = json!({"price_decimals": price_decimals,
            "quantity_decimals": quantity_decimals, "tick": 1, "lot": 1});
        c["limits"]["min_price"] = json!(1);
        c["money_decimals"] = json!((price_decimals + quantity_decimals).max(4));
        if c.get("fee_schedule").is_some_and(|f| !f.is_null()) {
            c["fee_schedule"]["instrument"] = json!(symbol);
        }
    }
    let binding: Binding = serde_json::from_value(v["binding"].clone()).unwrap();
    let config: Config = serde_json::from_value(v["core"].clone()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::create(&dir.path().join("wal"), config, 16 << 20).unwrap();
    let session = Session::new(binding, &engine, Default::default()).unwrap();
    (dir, engine, session)
}

/// A decimal string to integer atoms at `scale`, by hand.
fn atoms(text: &str, scale: u8) -> i64 {
    let (int, frac) = text.split_once('.').unwrap_or((text, ""));
    let frac = frac.trim_end_matches('0');
    assert!(
        frac.len() <= usize::from(scale),
        "{text} finer than scale {scale}"
    );
    let mut digits = format!("{int}{frac}");
    digits.extend(std::iter::repeat_n('0', usize::from(scale) - frac.len()));
    digits.parse().unwrap()
}

fn text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// The verbatim message bytes of one recording line.
fn message(line: &str) -> Option<&str> {
    let at = line.find(",\"r\":")?;
    line[at + 5..].strip_suffix('}')
}

fn committed(engine: &Engine) -> Option<Ladders> {
    let b = &engine.state().book;
    (b.invalid.is_none() && b.coverage.is_some()).then(|| {
        (
            b.bids.iter().map(|(p, q)| (*p, *q)).collect(),
            b.asks.iter().map(|(p, q)| (*p, *q)).collect(),
        )
    })
}

#[derive(Default)]
struct Naive {
    bids: BTreeMap<i64, i64>,
    asks: BTreeMap<i64, i64>,
    valid: bool,
}
impl Naive {
    fn set(&mut self, bid: bool, price: i64, quantity: i64) {
        let side = if bid { &mut self.bids } else { &mut self.asks };
        if quantity == 0 {
            side.remove(&price);
        } else {
            side.insert(price, quantity);
        }
    }
    fn view(&self) -> Option<Ladders> {
        self.valid.then(|| {
            (
                self.bids.iter().map(|(p, q)| (*p, *q)).collect(),
                self.asks.iter().map(|(p, q)| (*p, *q)).collect(),
            )
        })
    }
}

#[test]
fn recorded_kraken_book_matches_a_naive_rebuild_after_every_message() {
    let (_dir, mut engine, mut session) = setup(
        include_str!("../../../archive/kraken/examples/kraken-service.json"),
        "PF_XMRUSD",
        2,
        2,
    );
    let (mut naive, mut last_seq) = (Naive::default(), 0u64);
    let mut recv = 1_000u64;
    let (mut compared, mut deltas, mut trades, mut marks) = (0, 0, 0, 0);
    for line in KRAKEN.lines() {
        let Some(raw) = message(line) else { continue };
        let v: Value = serde_json::from_str(raw).unwrap();
        recv += 1_000;
        if v.get("event").is_some() || v["feed"] == "heartbeat" {
            session
                .transport_at(&mut engine, false, recv, recv)
                .unwrap();
            continue;
        }
        session
            .public_at(&mut engine, raw.as_bytes(), recv, recv)
            .unwrap();
        // Kraken futures-websocket/book: the snapshot is the full book; every
        // `book` message sets one level's absolute quantity; seq rises by 1.
        match v["feed"].as_str() {
            Some("book_snapshot") => {
                naive = Naive::default();
                for (key, bid) in [("bids", true), ("asks", false)] {
                    for l in v[key].as_array().unwrap() {
                        naive.set(
                            bid,
                            atoms(&text(&l["price"]), 2),
                            atoms(&text(&l["qty"]), 2),
                        );
                    }
                }
                naive.valid = true;
                last_seq = v["seq"].as_u64().unwrap();
            }
            Some("book") => {
                let seq = v["seq"].as_u64().unwrap();
                naive.valid &= seq == last_seq + 1;
                last_seq = seq;
                naive.set(
                    v["side"] == "buy",
                    atoms(&text(&v["price"]), 2),
                    atoms(&text(&v["qty"]), 2),
                );
                deltas += 1;
            }
            Some("trade") => trades += 1,
            Some("ticker") => marks += 1,
            _ => {}
        }
        assert_eq!(committed(&engine), naive.view(), "after {line:.120}");
        compared += usize::from(naive.valid);
    }
    // The excerpt holds one trade_snapshot (history, no fact) and no live trade.
    assert_eq!((deltas, trades, marks), (299, 0, 4));
    assert_eq!(
        compared, 305,
        "messages after the snapshot (incl. trade_snapshot)"
    );
    let state = engine.state();
    assert!(state.official_mark.is_some() && state.reference_price.is_some());
    assert!(state.last_public_trade.is_none());
}

#[test]
fn recorded_binance_book_matches_the_documented_snapshot_bridge() {
    let (_dir, mut engine, mut session) = setup(
        include_str!("../../../examples/binance-service.json"),
        "DOGEUSDC",
        6,
        0,
    );
    // Production reads every frame buffered since connecting only after the
    // REST snapshot is in hand: deliver the snapshot first, then the frames
    // recorded before its marker, then the rest.
    let mut held = Vec::new();
    let mut ordered: Vec<(bool, String)> = Vec::new();
    let mut have_snapshot = false;
    for line in BINANCE.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        if v["mk"] == "snapshot" {
            ordered.push((true, v["body"].as_str().unwrap().to_owned()));
            ordered.append(&mut held);
            have_snapshot = true;
        } else if let Some(raw) = message(line)
            && v["r"].get("data").is_some()
        {
            let entry = (false, raw.to_owned());
            if have_snapshot {
                ordered.push(entry);
            } else {
                held.push(entry);
            }
        }
    }
    let mut naive = Naive::default();
    let (mut anchor, mut last_u): (Option<u64>, u64) = (None, 0);
    let (mut recv, mut applied, mut dropped) = (1_000u64, 0, 0);
    for (snapshot, raw) in &ordered {
        recv += 1_000;
        session
            .public_at(&mut engine, raw.as_bytes(), recv, recv)
            .unwrap();
        let v: Value = serde_json::from_str(raw).unwrap();
        // "How to manage a local order book correctly" (USD-M futures).
        if *snapshot {
            naive = Naive::default();
            for (key, bid) in [("bids", true), ("asks", false)] {
                for l in v[key].as_array().unwrap() {
                    naive.set(bid, atoms(&text(&l[0]), 6), atoms(&text(&l[1]), 0));
                }
            }
            naive.valid = true;
            anchor = v["lastUpdateId"].as_u64();
        } else if v["data"]["e"] == "depthUpdate" {
            let d = &v["data"];
            let (first, u, pu) = (
                d["U"].as_u64().unwrap(),
                d["u"].as_u64().unwrap(),
                d["pu"].as_u64().unwrap(),
            );
            if let Some(l) = anchor {
                if u < l {
                    dropped += 1;
                    continue;
                }
                assert!(first <= l && l <= u, "bridge event must span lastUpdateId");
                anchor = None;
            } else {
                assert_eq!(pu, last_u, "pu must chain to the previous u");
            }
            last_u = u;
            for (key, bid) in [("b", true), ("a", false)] {
                for l in d[key].as_array().unwrap() {
                    naive.set(bid, atoms(&text(&l[0]), 6), atoms(&text(&l[1]), 0));
                }
            }
            applied += 1;
        }
        assert_eq!(committed(&engine), naive.view(), "after {raw:.120}");
    }
    assert_eq!((dropped, applied), (7, 12));
    assert_eq!(engine.state().book.sequence, last_u);
    // The recorder's connection carried no aggTrade or markPriceUpdate, so
    // the observation the model needs (index and mark) cannot be built.
    assert!(engine.state().official_mark.is_none());
    assert!(engine.state().last_ticker.is_some());
}

/// Feeds `lines` (verbatim recording lines) as the daemon would and returns,
/// per fed message, whether the committed book is valid, with the error text
/// of a refused message.
fn validity(
    engine: &mut Engine,
    session: &mut Session,
    messages: &[String],
) -> Vec<(bool, Option<String>)> {
    let mut recv = 1_000u64;
    messages
        .iter()
        .map(|raw| {
            recv += 1_000;
            let v: Value = serde_json::from_str(raw).unwrap();
            let error = if v.get("event").is_some() || v["feed"] == "heartbeat" {
                session.transport_at(engine, false, recv, recv).err()
            } else {
                session
                    .public_at(engine, raw.as_bytes(), recv, recv)
                    .err()
                    .map(|e| e.to_string())
            };
            (committed(engine).is_some(), error)
        })
        .collect()
}

/// The real Kraken excerpt with one `book` message removed: the first delta
/// after the hole must invalidate the book (seq rises by exactly 1 per
/// message), and not one message earlier. Reviewer addition: the excerpts
/// above hold no gap, so they cannot catch a disabled continuity check.
#[test]
fn recorded_kraken_book_with_one_delta_removed_invalidates_at_the_next_delta() {
    let (_dir, mut engine, mut session) = setup(
        include_str!("../../../archive/kraken/examples/kraken-service.json"),
        "PF_XMRUSD",
        2,
        2,
    );
    let mut messages: Vec<String> = KRAKEN
        .lines()
        .filter_map(message)
        .map(str::to_owned)
        .collect();
    let deltas: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| serde_json::from_str::<Value>(m).unwrap()["feed"] == "book")
        .map(|(i, _)| i)
        .collect();
    let removed = deltas[100];
    messages.remove(removed);
    // After removal the next delta sits at the removed index.
    let next = removed;
    let seen = validity(&mut engine, &mut session, &messages);
    assert!(seen[next - 1].0, "book valid before the hole");
    assert!(
        !seen[next].0,
        "book still valid after a missing seq: {:?}",
        seen[next]
    );
    assert!(seen[..next].iter().all(|(_, e)| e.is_none()));
}

/// The real Binance excerpt with one bridged depthUpdate removed: the next
/// one's `pu` no longer equals the previous `u`, so production must refuse
/// it as a parent gap and invalidate the book there.
#[test]
fn recorded_binance_book_with_one_diff_removed_reports_a_parent_gap_there() {
    let (_dir, mut engine, mut session) = setup(
        include_str!("../../../examples/binance-service.json"),
        "DOGEUSDC",
        6,
        0,
    );
    let mut held = Vec::new();
    let mut ordered: Vec<String> = Vec::new();
    let mut have_snapshot = false;
    for line in BINANCE.lines() {
        let v: Value = serde_json::from_str(line).unwrap();
        if v["mk"] == "snapshot" {
            ordered.push(v["body"].as_str().unwrap().to_owned());
            ordered.append(&mut held);
            have_snapshot = true;
        } else if let Some(raw) = message(line)
            && v["r"]["data"]["e"] == "depthUpdate"
        {
            if have_snapshot {
                ordered.push(raw.to_owned());
            } else {
                held.push(raw.to_owned());
            }
        }
    }
    // 1 snapshot, 7 dropped (u < L), then the bridge and 11 chained diffs.
    assert_eq!(ordered.len(), 1 + 7 + 12);
    let removed = 1 + 7 + 4;
    ordered.remove(removed);
    // Stop at the first diff after the hole: later diffs are refused as
    // "snapshot required" and replace the recorded reason.
    ordered.truncate(removed + 1);
    let seen = validity(&mut engine, &mut session, &ordered);
    assert!(seen[removed - 1].0, "book valid before the hole");
    assert!(!seen[removed].0, "book still valid after a pu gap");
    assert!(seen.iter().all(|(_, e)| e.is_none()));
    // The refusal is committed as a book invalidation with its reason, not
    // returned as an error.
    let reason = engine.state().book.invalid.clone().unwrap_or_default();
    assert!(reason.contains("parent gap"), "{reason}");
}
