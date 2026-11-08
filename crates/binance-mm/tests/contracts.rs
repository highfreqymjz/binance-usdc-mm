use binance_mm::{
    book::Book,
    models::{Hawkes, uniformize},
    orders::{Order, Pending, exposure},
    search::integer_reference,
};
use binance_protocol::{DepthDelta, DepthSnapshot, Units};
fn book() -> Book {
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
    b.snapshot(
        1,
        DepthSnapshot {
            last_update_id: 10,
            bids: vec![["99".into(), "10".into()]],
            asks: vec![["101".into(), "10".into()]],
        },
    )
    .unwrap();
    b
}
fn delta(first: u64, u: u64, pu: u64) -> DepthDelta {
    DepthDelta {
        e: "depthUpdate".into(),
        s: "TESTUSDC".into(),
        first,
        u,
        pu,
        event_ms: 0,
        transaction_ms: 0,
        b: vec![],
        a: vec![],
    }
}
#[test]
fn bridge_equality_and_gap_latches() {
    let mut b = book();
    assert!(b.apply(1, &delta(9, 10, 8)).unwrap());
    assert!(b.ready);
    assert!(!b.apply(1, &delta(9, 10, 8)).unwrap());
    assert!(b.apply(1, &delta(12, 12, 11)).is_err());
    assert!(!b.ready);
    assert!(b.apply(1, &delta(11, 11, 10)).is_err());
}
#[test]
fn first_gap_requires_new_snapshot() {
    let mut b = book();
    assert!(b.apply(1, &delta(11, 11, 10)).is_err());
    assert!(b.apply(1, &delta(9, 10, 8)).is_err());
}
#[test]
fn malformed_message_is_atomic() {
    let mut b = book();
    let mut d = delta(9, 11, 8);
    d.b = vec![["99".into(), "3".into()], ["98".into(), "bad".into()]];
    assert!(b.apply(1, &d).is_err());
    assert_eq!(b.bids[&99], 10);
    assert_eq!(b.last, 10);
}
#[test]
fn stale_epoch_cannot_mutate() {
    let mut b = book();
    assert!(b.apply(2, &delta(9, 11, 8)).is_err());
    assert_eq!(b.last, 10);
}
#[test]
fn unknown_amend_is_exclusive_and_fill_is_idempotent() {
    let mut o = Order::new(1, 100).unwrap();
    o.reconcile(100, 0, false).unwrap();
    o.begin(Pending::Amend { new_total: 250 }).unwrap();
    o.timeout();
    assert_eq!(exposure(0, &[o.clone()]).unwrap(), (0, 250));
    assert_eq!(o.fill(1, 40).unwrap(), 40);
    assert_eq!(o.fill(1, 40).unwrap(), 0);
    assert!(o.fill(1, 41).is_err());
    assert_eq!(exposure(40, &[o]).unwrap(), (40, 250));
}
#[test]
fn cancel_unknown_does_not_release() {
    let mut o = Order::new(-1, 100).unwrap();
    o.reconcile(100, 0, false).unwrap();
    o.begin(Pending::Cancel).unwrap();
    o.timeout();
    assert_eq!(exposure(0, &[o]).unwrap(), (-100, 0));
}
#[test]
fn uniformization_matches_erlang() {
    let q = vec![vec![-2., 2., 0.], vec![0., -2., 2.], vec![0., 0., 0.]];
    let (p, tail) = uniformize(&q, &[1., 0., 0.], 0.5, 1e-12, 100).unwrap();
    assert!((p[2] - (1. - 2. * (-1f64).exp())).abs() < 1e-12);
    assert!(tail <= 1e-12);
    assert!(uniformize(&q, &[1., 0., 0.], 0.5, 1e-12, 1).is_err());
}
#[test]
fn hawkes_memory_decay_and_certificate() {
    let mut h = Hawkes::new(vec![2.], vec![vec![vec![0.5]]]).unwrap();
    h.observe(0., 0, 1.).unwrap();
    assert_eq!(h.rates(&[1.]).unwrap(), vec![2.]);
    h.advance(0.5).unwrap();
    assert!((h.rates(&[1.]).unwrap()[0] - (1. + (-1f64).exp())).abs() < 1e-12);
    assert!(Hawkes::new(vec![1.], vec![vec![vec![1.]]]).is_err());
}
#[test]
fn dynamic_sizes_and_nonconcavity() {
    for (a, want) in [(0.000201, 1005), (0.0004968, 2484)] {
        let s = integer_reference(0, 10000, 10001, |k| {
            let n = k as f64 / 10.;
            Ok(Some(a * n - 0.000001 * n * n))
        })
        .unwrap();
        assert_eq!(s.lots, want);
        assert!(s.complete)
    }
    let s = integer_reference(0, 10, 11, |k| {
        Ok(Some(if k == 9 {
            10.
        } else if k == 2 {
            5.
        } else {
            0.
        }))
    })
    .unwrap();
    assert_eq!(s.lots, 9);
    assert!(
        !integer_reference(0, 10, 3, |k| Ok(Some(k as f64)))
            .unwrap()
            .complete
    );
}
#[test]
fn protocol_ambiguity_and_decimal() {
    use binance_protocol::*;
    assert_eq!(classify(503, "Unknown error"), Outcome::Unknown);
    assert_eq!(classify(503, "Service Unavailable."), Outcome::Rejected);
    assert_eq!(classify(408, ""), Outcome::Unknown);
    assert_eq!(atoms("0.0001", 4).unwrap(), 1);
    assert!(atoms("0.00001", 4).is_err());
}

#[test]
fn finite_snapshot_coverage_cannot_be_invented_from_outer_updates() {
    let mut b = book();
    b.apply(1, &delta(9, 10, 8)).unwrap();
    assert!(b.tradable());
    assert_eq!(b.quantity_at(1, 98).unwrap(), None);
    assert_eq!(b.quantity_at(1, 100).unwrap(), Some(0));
    let mut d = delta(11, 11, 10);
    d.b = vec![["99".into(), "0".into()], ["90".into(), "5".into()]];
    b.apply(1, &d).unwrap();
    assert!(b.ready);
    assert!(!b.tradable());
    assert_eq!(b.quantity_at(1, 90).unwrap(), Some(5));
    assert_eq!(b.quantity_at(1, 98).unwrap(), None);
}

#[test]
fn prospective_cross_rejects_both_sides_atomically() {
    let mut b = book();
    b.apply(1, &delta(9, 10, 8)).unwrap();
    let mut d = delta(11, 11, 10);
    d.b = vec![["99".into(), "0".into()], ["103".into(), "5".into()]];
    d.a = vec![["101".into(), "0".into()], ["102".into(), "5".into()]];
    assert!(b.apply(1, &d).is_err());
    assert_eq!(b.bids.get(&99), Some(&10));
    assert_eq!(b.asks.get(&101), Some(&10));
    assert_eq!(b.last, 10);
    assert!(!b.ready);
}
