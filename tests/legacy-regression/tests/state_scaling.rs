//! Derived indexes (active orders, missing-fee count) must always equal what a full scan
//! of the primary data would give, and per-event cost must not grow with order history.
use binance_mm::{
    ledger::Trade,
    risk::RiskMandate,
    runtime::{Config, Event, State},
};
use std::collections::BTreeSet;

fn config(maximum_orders: usize) -> Config {
    Config {
        symbol: "TESTUSDC".into(),
        initial_cash: 1_000_000,
        mandate: RiskMandate {
            capital_product_atoms: 1_000_000,
            protected_product_atoms: 900_000,
            maximum_loss_product_atoms: 100_000,
            max_absolute_quantity_atoms: 100,
            experiment_loss_product_atoms: 1000,
            provenance: "synthetic test mandate; not live authorization".into(),
        },
        rule_version: 1,
        maximum_orders,
        accounting: None,
    }
}

/// Deterministic xorshift64* generator so failures reproduce without extra dependencies.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn brute_active(s: &State) -> BTreeSet<String> {
    s.orders
        .iter()
        .filter(|(_, o)| !o.terminal)
        .map(|(id, _)| id.clone())
        .collect()
}

fn indexed_active(s: &State) -> BTreeSet<String> {
    s.active_orders().map(|(id, _)| id.clone()).collect()
}

fn random_event(rng: &mut Rng, s: &State, next_id: &mut u64, next_trade: &mut u64) -> Event {
    let ids: Vec<String> = s.orders.keys().cloned().collect();
    let pick = |rng: &mut Rng| -> String {
        if ids.is_empty() {
            "missing".to_string()
        } else {
            ids[rng.below(ids.len() as u64) as usize].clone()
        }
    };
    match rng.below(8) {
        0 | 1 => {
            *next_id += 1;
            Event::Prepare {
                client_id: format!("o{next_id}"),
                side: if rng.below(2) == 0 { 1 } else { -1 },
                total: 1 + rng.below(20) as i64,
                rule_version: 1,
            }
        }
        2 => Event::SendAttempt {
            client_id: pick(rng),
        },
        3 => {
            let id = pick(rng);
            let (total, filled) = s
                .orders
                .get(&id)
                .map(|o| (o.total, o.filled))
                .unwrap_or((1, 0));
            Event::ObserveOrder {
                client_id: id,
                total,
                filled,
                terminal: rng.below(2) == 0,
            }
        }
        4 => Event::BeginCancel {
            client_id: pick(rng),
        },
        5 => Event::Timeout {
            client_id: pick(rng),
        },
        6 => {
            let id = pick(rng);
            let (side, room) = s
                .orders
                .get(&id)
                .map(|o| (o.side, o.remaining_bound()))
                .unwrap_or((1, 1));
            *next_trade += 1;
            Event::Trade {
                client_id: id,
                trade: Trade {
                    symbol: "TESTUSDC".into(),
                    id: *next_trade,
                    side,
                    quantity: 1 + rng.below(room.max(1) as u64) as i64,
                    price: 100,
                    // Mostly fee-complete; some Lite-style fills keep the fee unknown.
                    fee: if rng.below(4) == 0 { None } else { Some(1) },
                },
            }
        }
        _ => {
            let id = pick(rng);
            let total = s.orders.get(&id).map(|o| o.total + 1).unwrap_or(2);
            Event::BeginAmend {
                client_id: id,
                total,
            }
        }
    }
}

#[test]
fn derived_indexes_match_full_scan_and_rebuild() {
    for seed in 1..=40u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let mut s = State::new(config(6)).unwrap();
        let (mut next_id, mut next_trade) = (0u64, 0u64);
        for step in 0..400 {
            let event = random_event(&mut rng, &s, &mut next_id, &mut next_trade);
            let before = s.generation;
            match s.apply(&event) {
                Ok(()) => assert_eq!(s.generation, before + 1),
                // Rejected events must leave state untouched (all-or-nothing).
                Err(_) => assert_eq!(s.generation, before),
            }
            assert_eq!(
                indexed_active(&s),
                brute_active(&s),
                "seed {seed} step {step}: active index diverged after {event:?}"
            );
            // A serialize/deserialize round trip rebuilds every derived index from primary
            // data; the incrementally maintained values must agree with the rebuild.
            let rebuilt: State = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
            assert_eq!(indexed_active(&rebuilt), indexed_active(&s));
            assert_eq!(rebuilt.ledger.missing_fees(), s.ledger.missing_fees());
            assert_eq!(rebuilt.ledger, s.ledger);
        }
    }
}

#[test]
fn terminal_orders_leave_capacity_and_exposure() {
    // Capacity counts only live orders: many finished orders must not block new intents.
    let mut s = State::new(config(1)).unwrap();
    for i in 0..50 {
        let id = format!("done-{i}");
        s.apply(&Event::Prepare {
            client_id: id.clone(),
            side: 1,
            total: 100,
            rule_version: 1,
        })
        .unwrap();
        s.apply(&Event::SendAttempt {
            client_id: id.clone(),
        })
        .unwrap();
        s.apply(&Event::ObserveOrder {
            client_id: id,
            total: 100,
            filled: 0,
            terminal: true,
        })
        .unwrap();
    }
    assert_eq!(s.active_orders().count(), 0);
    // A full-size order still fits the 100-lot mandate because finished orders add nothing.
    s.apply(&Event::Prepare {
        client_id: "live".into(),
        side: 1,
        total: 100,
        rule_version: 1,
    })
    .unwrap();
    // The single live slot is now taken.
    assert!(
        s.apply(&Event::Prepare {
            client_id: "extra".into(),
            side: -1,
            total: 1,
            rule_version: 1,
        })
        .is_err()
    );
}

/// Manual check (release build): `cargo test --release -p legacy-regression --test state_scaling -- --ignored --nocapture`.
/// Before this change the mean cost grew linearly (about 11 µs at 0 and 1.6 ms at 20k
/// finished orders on an Apple M-series laptop).
#[test]
#[ignore]
fn apply_cost_does_not_grow_with_history() {
    use std::time::Instant;
    fn cycle(s: &mut State, id: String) {
        s.apply(&Event::Prepare {
            client_id: id.clone(),
            side: 1,
            total: 1,
            rule_version: 1,
        })
        .unwrap();
        s.apply(&Event::SendAttempt {
            client_id: id.clone(),
        })
        .unwrap();
        s.apply(&Event::ObserveOrder {
            client_id: id,
            total: 1,
            filled: 0,
            terminal: true,
        })
        .unwrap();
    }
    let mut s = State::new(config(4)).unwrap();
    let mut built = 0usize;
    let mut means = vec![];
    for n in [1_000usize, 20_000, 100_000] {
        while built < n {
            cycle(&mut s, format!("h{built}"));
            built += 1;
        }
        let reps = 1_000;
        let t = Instant::now();
        for j in 0..reps {
            cycle(&mut s, format!("m{n}-{j}"));
        }
        built += reps;
        let mean_us = t.elapsed().as_secs_f64() * 1e6 / (3.0 * reps as f64);
        println!("history_orders={n:>7} mean_apply_us={mean_us:>8.2}");
        means.push(mean_us);
    }
    // Logarithmic growth is expected; linear growth would be ~100x here.
    assert!(
        means[2] < means[0] * 5.0,
        "per-event cost grows with history: {means:?}"
    );
}
