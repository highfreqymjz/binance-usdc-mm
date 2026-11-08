use binance_mm::{
    belief::RunLength,
    journal::Journal,
    ledger::{Ledger, Trade},
    orders::Pending,
    queue::QueueBelief,
    risk::{Bracket, RiskMandate, expected_shortfall, maintenance},
    runtime::{Config, DurableEngine, Event},
};
use std::{
    collections::BTreeMap,
    io::{Seek, SeekFrom, Write},
};
fn config() -> Config {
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
        maximum_orders: 4,
        accounting: None,
    }
}
fn prepare(id: &str, total: i64) -> Event {
    Event::Prepare {
        client_id: id.into(),
        side: 1,
        total,
        rule_version: 1,
    }
}
fn trade(fee: Option<i128>) -> Trade {
    Trade {
        symbol: "TESTUSDC".into(),
        id: 1,
        side: 1,
        quantity: 20,
        price: 100,
        fee,
    }
}
#[test]
fn lite_then_full_fees_apply_once() {
    let mut l = Ledger::new("TESTUSDC".into(), 10000);
    assert_eq!(l.trade(trade(None)).unwrap(), 20);
    assert_eq!(l.cash_product_atoms, 8000);
    assert_eq!(l.missing_fees(), 1);
    assert_eq!(l.trade(trade(Some(3))).unwrap(), 0);
    assert_eq!(l.cash_product_atoms, 7997);
    l.trade(trade(Some(3))).unwrap();
    assert_eq!(l.wealth(100).unwrap(), 9997);
    assert_eq!(l.missing_fees(), 0);
    assert!(l.trade(trade(Some(4))).is_err());
    assert_eq!(l.cash_product_atoms, 7997);
}
#[test]
fn cash_events_exact_once_and_conflicts() {
    let mut l = Ledger::new("TESTUSDC".into(), 10000);
    l.cash_event("funding1".into(), -40).unwrap();
    l.cash_event("funding1".into(), -40).unwrap();
    assert_eq!(l.cash_product_atoms, 9960);
    assert!(l.cash_event("funding1".into(), -41).is_err());
}
#[test]
fn durable_crash_retains_unknown_and_blocks_repeat() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = DurableEngine::create(&p, config(), 10000).unwrap();
    e.apply(prepare("a", 100)).unwrap();
    e.apply(Event::SendAttempt {
        client_id: "a".into(),
    })
    .unwrap();
    drop(e);
    let mut s = DurableEngine::recover(&p, 10000).unwrap();
    assert_eq!(s.orders["a"].pending, Pending::UnknownPlace);
    assert!(
        s.apply(&Event::SendAttempt {
            client_id: "a".into()
        })
        .is_err()
    );
    assert!(s.apply(&prepare("b", 1)).is_err());
}
#[test]
fn atomic_overbudget_amend_and_late_fee_replay() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = DurableEngine::create(&p, config(), 10000).unwrap();
    e.apply(prepare("a", 50)).unwrap();
    e.apply(Event::ObserveOrder {
        client_id: "a".into(),
        total: 50,
        filled: 0,
        terminal: false,
    })
    .unwrap();
    let before = e.state().generation;
    assert!(
        e.apply(Event::BeginAmend {
            client_id: "a".into(),
            total: 101
        })
        .is_err()
    );
    assert_eq!(e.state().generation, before);
    assert_eq!(e.state().orders["a"].pending, Pending::None);
    e.apply(Event::Trade {
        client_id: "a".into(),
        trade: trade(None),
    })
    .unwrap();
    e.apply(Event::Trade {
        client_id: "a".into(),
        trade: trade(Some(3)),
    })
    .unwrap();
    let expected = e.state().ledger.clone();
    drop(e);
    let s = DurableEngine::recover(&p, 10000).unwrap();
    assert_eq!(s.ledger, expected);
    assert_eq!(s.orders["a"].filled, 20);
}
#[test]
fn rule_change_rejects_old_send() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut e = DurableEngine::create(&p, config(), 10000).unwrap();
    e.apply(prepare("a", 50)).unwrap();
    e.apply(Event::RulesChanged { version: 2 }).unwrap();
    assert!(
        e.apply(Event::SendAttempt {
            client_id: "a".into()
        })
        .is_err()
    );
}
#[test]
fn wal_truncation_is_not_clean_eof() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut j = Journal::create(&p, 10000).unwrap();
    j.append(&serde_json::json!({"event":1})).unwrap();
    drop(j);
    let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    let len = f.metadata().unwrap().len();
    f.set_len(len - 1).unwrap();
    assert!(Journal::read(&p, 10000).is_err());
}
#[test]
fn wal_detects_tamper_and_create_does_not_overwrite() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut j = Journal::create(&p, 10000).unwrap();
    j.append(&42).unwrap();
    assert!(Journal::create(&p, 10000).is_err());
    drop(j);
    let mut f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();
    f.seek(SeekFrom::Start(15)).unwrap();
    f.write_all(b"X").unwrap();
    assert!(Journal::read(&p, 10000).is_err());
}
#[test]
fn wal_i128_roundtrip() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("wal");
    let mut j = Journal::create(&p, 10000).unwrap();
    let n = i128::MAX / 2;
    j.append(&n).unwrap();
    drop(j);
    let r = Journal::read(&p, 10000).unwrap();
    let got: i128 = serde_json::from_value(r[0].payload.clone()).unwrap();
    assert_eq!(n, got);
}
#[test]
fn weighted_tail_handles_partial_probability() {
    assert!(
        (expected_shortfall(&[(0., 0.8), (10., 0.15), (100., 0.05)], 0.9).unwrap() - 55.).abs()
            < 1e-10
    );
    assert!(expected_shortfall(&[(0., 0.)], 0.9).is_err());
}
#[test]
fn margin_brackets_round_up_and_reject_unknown() {
    let bs = vec![
        Bracket {
            floor: 0,
            cap: 100,
            rate_numerator: 1,
            rate_denominator: 10,
            cumulative: 0,
        },
        Bracket {
            floor: 100,
            cap: 200,
            rate_numerator: 2,
            rate_denominator: 10,
            cumulative: 10,
        },
    ];
    assert_eq!(maintenance(99, &bs).unwrap(), 10);
    assert_eq!(maintenance(101, &bs).unwrap(), 11);
    assert!(maintenance(200, &bs).is_err());
}
#[test]
fn queue_service_less_than_ahead_never_negative_fill() {
    let mut q = QueueBelief::new(BTreeMap::from([((10, 20), 1.)])).unwrap();
    let f = q.consume(3, None).unwrap();
    assert_eq!(f, BTreeMap::from([(0, 1.)]));
    assert_eq!(q.mass, BTreeMap::from([((7, 20), 1.)]));
}
#[test]
fn queue_conditions_on_fill_and_impossible_evidence_atomic() {
    let mut q = QueueBelief::new(BTreeMap::from([((0, 20), 0.5), ((10, 20), 0.5)])).unwrap();
    let before = q.mass.clone();
    assert!(q.consume(5, Some(10)).is_err());
    assert_eq!(q.mass, before);
    q.consume(5, Some(5)).unwrap();
    assert_eq!(q.mass, BTreeMap::from([((0, 15), 1.)]));
}
#[test]
fn changepoint_one_shared_likelihood_and_log_stability() {
    let mut b = RunLength::default();
    b.update(&[0.1], &[-1000.], -1000.).unwrap();
    assert!((b.weights[0] - 0.1).abs() < 1e-12);
    assert!((b.weights[1] - 0.9).abs() < 1e-12);
    b.update(&[1., 1.], &[-1000., -1000.], -1000.).unwrap();
    assert_eq!(b.weights[0], 1.);
}
#[test]
fn limit_domain_uses_actual_steps_and_minimum_notional() {
    let rules = binance_protocol::rules::LimitRules {
        symbol: "TESTUSDC".into(),
        version: 1,
        units: binance_protocol::Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 5,
            lot: 3,
        },
        min_price: 5,
        max_price: 1000,
        min_quantity: 4,
        max_quantity: 40,
        min_notional_product_atoms: 100,
    };
    assert_eq!(rules.quantity_domain(10, false).unwrap(), Some((4, 13)));
    assert!(rules.check(10, 9, false).is_err());
    assert!(rules.check(10, 12, false).is_ok());
    assert_eq!(rules.quantity_domain(10, true).unwrap(), Some((2, 13)));
    assert!(rules.quantity_domain(11, false).is_err());
}
#[test]
fn private_trade_lite_and_full_with_unknown_fee_asset() {
    let units = binance_protocol::Units {
        price_decimals: 2,
        quantity_decimals: 3,
        tick: 1,
        lot: 1,
    };
    let lite=br#"{"e":"TRADE_LITE","E":1,"T":1,"s":"TESTUSDC","S":"BUY","c":"a","i":1,"t":2,"l":"0.020","L":"100.00"}"#;
    let l = binance_protocol::private::execution(lite, &units, "TESTUSDC", "USDC").unwrap();
    assert_eq!(l.last_quantity, 20);
    assert_eq!(l.last_price, 10000);
    assert_eq!(l.fee, None);
    let full=br#"{"e":"ORDER_TRADE_UPDATE","E":2,"T":1,"o":{"s":"TESTUSDC","S":"BUY","ps":"BOTH","c":"a","i":1,"t":2,"l":"0.020","L":"100.00","z":"0.020","q":"0.050","x":"TRADE","X":"PARTIALLY_FILLED","N":"BNB","n":"0.001"}}"#;
    let f = binance_protocol::private::execution(full, &units, "TESTUSDC", "USDC").unwrap();
    assert_eq!(f.last_quantity, l.last_quantity);
    assert_eq!(f.fee, None);
    assert_eq!(f.fee_asset.as_deref(), Some("BNB"));
    assert_eq!(f.fee_raw.as_deref(), Some("0.001"));
}

#[test]
fn fine_fee_never_loses_fill_and_money_ledger_is_exact() {
    let units = binance_protocol::Units {
        price_decimals: 2,
        quantity_decimals: 3,
        tick: 1,
        lot: 1,
    };
    let raw = br#"{"e":"ORDER_TRADE_UPDATE","E":2,"T":1,"o":{"s":"TESTUSDC","S":"BUY","ps":"BOTH","c":"a","i":1,"t":2,"l":"0.020","L":"100.00","z":"0.020","q":"0.050","x":"TRADE","X":"PARTIALLY_FILLED","N":"USDC","n":"0.00000001"}}"#;
    let legacy = binance_protocol::private::execution(raw, &units, "TESTUSDC", "USDC").unwrap();
    assert_eq!(legacy.last_quantity, 20);
    assert_eq!(legacy.fee, None);
    assert_eq!(legacy.fee_raw.as_deref(), Some("0.00000001"));
    let full =
        binance_protocol::private::execution_with_money_scale(raw, &units, "TESTUSDC", "USDC", 18)
            .unwrap();
    assert_eq!(full.fee, Some(10_000_000_000));
    let capital = 1000 * 10_i128.pow(18);
    let mut ledger = Ledger::with_money_scale("TESTUSDC".into(), capital, &units, 18).unwrap();
    let mut t = Trade {
        symbol: "TESTUSDC".into(),
        id: 2,
        side: 1,
        quantity: 20,
        price: 10000,
        fee: None,
    };
    ledger.trade(t.clone()).unwrap();
    assert_eq!(ledger.wealth(10000).unwrap(), capital);
    t.fee = full.fee;
    ledger.trade(t.clone()).unwrap();
    ledger.trade(t).unwrap();
    assert_eq!(ledger.position, 20);
    assert_eq!(ledger.wealth(10000).unwrap(), capital - 10_000_000_000);
    assert!(Ledger::with_money_scale("TESTUSDC".into(), capital, &units, 4).is_err());
}

fn private_config() -> Config {
    let mut c = config();
    c.accounting = Some(binance_mm::runtime::Accounting {
        units: binance_protocol::Units {
            price_decimals: 0,
            quantity_decimals: 0,
            tick: 1,
            lot: 1,
        },
        money_scale: 0,
        fee_asset: "USDC".into(),
    });
    c
}
fn frame(value: serde_json::Value) -> Event {
    Event::PrivateFrame {
        raw: value.to_string(),
    }
}
fn full(time: u64, trade: u64, qty: i64, cumulative: i64, status: &str) -> Event {
    frame(
        serde_json::json!({"e":"ORDER_TRADE_UPDATE","E":time,"T":time,"o":{"s":"TESTUSDC","S":"BUY","ps":"BOTH","c":"a","i":1,"t":trade,"l":qty.to_string(),"L":"100","z":cumulative.to_string(),"q":"50","x":if qty>0 {"TRADE"} else {"NEW"},"X":status,"N":"USDC","n":"1"}}),
    )
}
#[test]
fn private_cumulative_gap_resolves_without_losing_out_of_order_fills() {
    let mut s = binance_mm::runtime::State::new(private_config()).unwrap();
    s.apply(&prepare("a", 50)).unwrap();
    s.apply(&full(3, 2, 10, 30, "PARTIALLY_FILLED")).unwrap();
    assert_eq!(s.ledger.position, 10);
    assert!(s.evidence.issues.contains("fill_gap:a"));
    s.apply(&full(2, 1, 20, 20, "PARTIALLY_FILLED")).unwrap();
    assert_eq!(s.ledger.position, 30);
    assert!(s.evidence.issues.is_empty());
    s.apply(&full(3, 2, 10, 30, "PARTIALLY_FILLED")).unwrap();
    assert_eq!(s.ledger.position, 30);
    assert_eq!(s.orders["a"].filled, 30);
    assert_eq!(s.ledger.cash_product_atoms, 996998);
}
#[test]
fn fill_does_not_confirm_cancel_and_unknown_fees_do_not_block_cancel() {
    let mut s = binance_mm::runtime::State::new(private_config()).unwrap();
    s.apply(&prepare("a", 50)).unwrap();
    s.apply(&full(1, 0, 0, 0, "NEW")).unwrap();
    s.apply(&Event::BeginCancel {
        client_id: "a".into(),
    })
    .unwrap();
    let lite = frame(
        serde_json::json!({"e":"TRADE_LITE","E":2,"T":2,"s":"TESTUSDC","S":"BUY","c":"a","i":1,"t":1,"l":"20","L":"100"}),
    );
    s.apply(&lite).unwrap();
    assert_eq!(s.orders["a"].pending, Pending::Cancel);
    s.apply(&Event::SendAttempt {
        client_id: "a".into(),
    })
    .unwrap();
    s.apply(&full(3, 1, 20, 20, "PARTIALLY_FILLED")).unwrap();
    assert_eq!(s.orders["a"].pending, Pending::Cancel);
    assert_eq!(s.ledger.position, 20);
}
#[test]
fn account_partial_update_does_not_clear_position_or_double_book_cash() {
    let mut s = binance_mm::runtime::State::new(private_config()).unwrap();
    let update = |time, p| {
        frame(
            serde_json::json!({"e":"ACCOUNT_UPDATE","E":time,"T":time,"a":{"m":"ORDER","B":[{"a":"USDC","wb":"1000","cw":"990","bc":"0"}],"P":p}}),
        )
    };
    s.apply(&update(
        1,
        serde_json::json!([{"s":"TESTUSDC","ps":"BOTH","pa":"0","mt":"isolated","iw":"10"}]),
    ))
    .unwrap();
    s.apply(&update(2, serde_json::json!([]))).unwrap();
    assert_eq!(s.evidence.positions["TESTUSDC"].1.isolated_wallet, 10);
    assert_eq!(s.ledger.cash_product_atoms, 1000000);
    assert!(s.evidence.issues.is_empty());
    s.apply(&update(
        3,
        serde_json::json!([{"s":"TESTUSDC","ps":"BOTH","pa":"9","mt":"isolated","iw":"10"}]),
    ))
    .unwrap();
    assert!(
        s.evidence
            .issues
            .contains("position_reconciliation:TESTUSDC")
    );
    assert!(s.apply(&prepare("b", 10)).is_err());
}
#[test]
fn private_fault_and_orphan_survive_durable_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private.wal");
    let mut e = DurableEngine::create(&path, private_config(), 65536).unwrap();
    e.apply(full(1, 1, 20, 20, "PARTIALLY_FILLED")).unwrap();
    e.apply(Event::PrivateFrame {
        raw: "malformed".into(),
    })
    .unwrap();
    assert_eq!(e.state().ledger.position, 20);
    assert!(e.state().evidence.issues.contains("orphan:a"));
    let state = DurableEngine::recover(&path, 65536).unwrap();
    assert_eq!(state.ledger.position, 20);
    assert_eq!(state.evidence.issues, e.state().evidence.issues);
    assert_eq!(Journal::read(&path, 65536).unwrap().len(), 3);
}
