//! Offline decoder benchmark. Each argument is SYMBOL:price_decimals:quantity_decimals:path.
use exchange_connectors::protocol::market::Scope;
use mm_core::{Units, joint::controller::Identity};
use sha2::{Digest, Sha256};
use std::{hint::black_box, time::Instant};

fn main() {
    let mut data = Vec::new();
    for arg in std::env::args().skip(1) {
        let mut fields = arg.splitn(4, ':');
        let identity = Identity {
            venue: "binance".into(),
            account: "offline".into(),
            instrument: fields.next().unwrap().into(),
            settlement_currency: "USDC".into(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        };
        let units = Units {
            price_decimals: fields.next().unwrap().parse().unwrap(),
            quantity_decimals: fields.next().unwrap().parse().unwrap(),
            tick: 1,
            lot: 1,
        };
        let raw = std::fs::read_to_string(fields.next().unwrap()).unwrap();
        data.push((Scope::new(&identity, units), raw));
    }
    let rows: Vec<_> = data
        .iter()
        .flat_map(|(scope, raw)| raw.lines().map(move |line| (scope, line)))
        .collect();
    assert!(!rows.is_empty());
    let mut hash = Sha256::new();
    for (scope, line) in &rows {
        let frame = scope.frame(line, 1).unwrap();
        frame.event.unwrap();
        hash.update(frame.evidence_sha256);
    }
    println!("frames={} digest={:x}", rows.len(), hash.finalize());
    for _ in 0..5 {
        let start = Instant::now();
        for (scope, line) in &rows {
            black_box(scope.frame(black_box(line), 1).unwrap());
        }
        println!(
            "ns/frame {:.2}",
            start.elapsed().as_nanos() as f64 / rows.len() as f64
        );
    }
}
