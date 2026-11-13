//! A Binance USD-M recording (real DOGEUSDC depth excerpt, see
//! `fixtures/recorded/SOURCES.md`; mark prices and trades added here in the
//! documented `/market` shape with made-up values) reaches both offline
//! consumers through one reader: the training exporter (production session
//! and kernel) and the passive replay (production decoder). Both see the
//! same book. Offline only; not verified against a live venue.
use exchange_connectors::{
    execution::Binding,
    passive_replay::{BinanceFeed, Feed},
    training_export::{Exporter, Spec, replay_binance},
};
use mm_core::engine::Config;
use serde_json::{Value, json};

const DOGE: &str =
    include_str!("fixtures/recorded/bn-20261113-03-r1794538881-DOGEUSDC-excerpt.ndjson");

fn units() -> trading_types::Units {
    trading_types::Units {
        price_decimals: 6,
        quantity_decimals: 0,
        tick: 10,
        lot: 1,
    }
}
fn service() -> (Binding, Config) {
    let mut c: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    for path in ["/binding/contract", "/core/contract"] {
        let k = c.pointer_mut(path).unwrap();
        k["identity"]["instrument"] = json!("DOGEUSDC");
        k["limits"]["symbol"] = json!("DOGEUSDC");
        k["limits"]["units"] =
            json!({"price_decimals": 6, "quantity_decimals": 0, "tick": 10, "lot": 1});
        k["limits"]["min_price"] = json!(10);
        k["limits"]["max_quantity"] = json!(1i64 << 53);
        k["money_decimals"] = json!(6);
        if k.get("fee_schedule").is_some_and(|f| !f.is_null()) {
            k["fee_schedule"]["instrument"] = json!("DOGEUSDC");
        }
    }
    c["core"]["maximum_book_levels"] = json!(1_000_000);
    c["core"]["mandate"]["max_absolute_quantity_atoms"] = json!(1i64 << 53);
    (
        serde_json::from_value(c["binding"].clone()).unwrap(),
        serde_json::from_value(c["core"].clone()).unwrap(),
    )
}
fn spec() -> Spec {
    serde_json::from_value(json!({
        "features": ["BestBid", "MarkPrice"],
        "observation": ["Conditioned", "Conditioned"],
        "initial": {"mode": 0, "coordinates": [6500.0, 6500.0]},
        "initial_flow": "keep",
        "support": {"minimum_spread_ticks": 1, "maximum_spread_ticks": 1000, "maximum_order_lots": 1,
            "maximum_inventory_lots": 1, "minimum_reference": 1, "maximum_reference": 1_000_000,
            "minimum_official_mark": 1, "maximum_official_mark": 1_000_000, "max_step_seconds": 0.05,
            "max_steps": 100000, "tolerance": 1e-6, "maximum_money_projection_error": 1e-9},
        "maximum_market_age_ns": 3_000_000_000u64,
    }))
    .unwrap()
}
/// `/market` lines between the excerpt's first and last receive times:
/// a mark price every 200 ms and an aggregate trade every 300 ms.
fn market() -> String {
    let m: Vec<u64> = DOGE
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok()?["m"].as_u64())
        .collect();
    let (first, last) = (m[0], *m.last().unwrap());
    let mut out = vec![];
    let mut id = 1_000;
    let mut t = first;
    while t < last {
        let ms = 1_794_538_881_000 + (t - first) / 1_000_000;
        // The recorder's line layout: c, w, m, then the verbatim message.
        let line = |t: u64, r: Value| format!("{{\"c\":1,\"w\":{t},\"m\":{t},\"r\":{r}}}");
        out.push(line(
            t,
            json!({"stream": "dogeusdc@markPrice@1s", "data": {
            "e": "markPriceUpdate", "E": ms, "s": "DOGEUSDC", "p": "0.06515000", "P": "0.06515",
            "i": "0.06514000", "r": "0.00010000", "T": 1_794_556_800_000u64}}),
        ));
        if (t - first) % 300_000_000 < 100_000_000 {
            id += 1;
            out.push(line(
                t + 1,
                json!({"stream": "dogeusdc@aggTrade", "data": {
                "e": "aggTrade", "E": ms, "a": id, "s": "DOGEUSDC", "p": "0.065150", "q": "100",
                "nq": "100", "f": id, "l": id, "T": ms, "m": true}}),
            ));
        }
        t += 100_000_000;
    }
    out.join("\n")
}

#[test]
fn the_exporter_and_the_passive_replay_read_one_binance_recording_alike() {
    let (binding, core) = service();
    let dir = tempfile::tempdir().unwrap();
    let mut exporter = Exporter::new(binding, core, spec(), &dir.path().join("scratch")).unwrap();
    let report = replay_binance(
        &mut exporter,
        std::io::Cursor::new(DOGE),
        std::io::Cursor::new(market()),
        "DOGEUSDC",
        None,
    )
    .unwrap();
    assert_eq!(report.snapshots_used, 1);
    let dataset = exporter
        .finish("binance_l2_recording", "DOGEUSDC", vec![])
        .unwrap();
    assert_eq!(
        dataset.sequences.len(),
        1,
        "{:?} {:?} {:?}",
        dataset.breaks,
        dataset.refused,
        dataset.signatures
    );
    let records = &dataset.sequences[0].received;
    assert!(
        dataset.signatures.contains_key("book_delta"),
        "{:?}",
        dataset.signatures
    );
    assert!(
        dataset.signatures.contains_key("trade"),
        "{:?}",
        dataset.signatures
    );
    assert!(records.len() > 20, "{}", records.len());
    // Receive times strictly increase (no shared physical timestamp).
    assert!(records.windows(2).all(|w| w[0].end < w[1].end));

    let mut feed = BinanceFeed::new(
        std::io::Cursor::new(DOGE),
        std::io::Cursor::new(market()),
        "DOGEUSDC",
        units(),
    )
    .unwrap();
    let mut trades = 0;
    while let Some(events) = feed.next_events().unwrap() {
        trades += events
            .iter()
            .filter(|e| {
                matches!(
                    e.event,
                    exchange_connectors::passive_replay::Event::Trade { .. }
                )
            })
            .count();
    }
    assert!(trades >= 3, "{trades}");
    // The last exported best bid (a feature in ticks) is the replay's
    // final best bid.
    let bid_atoms = feed
        .canonical()
        .bids
        .last_key_value()
        .map(|(p, _)| *p)
        .unwrap();
    assert_eq!(
        records.last().unwrap().features[0],
        Some((bid_atoms / 10) as f64)
    );
    assert_eq!(feed.book().best_bid().unwrap().0 * 10, bid_atoms);
}
