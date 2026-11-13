//! Review P10 (wealth): the risk mandate is measured on trading results,
//! the fee gate on the leg a quote adds, and kernel time in integer
//! nanoseconds.
use super::*;

fn state() -> State {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    State::new(serde_json::from_value(fixture["core"].clone()).unwrap()).unwrap()
}
fn cash(state: &mut State, id: &str, delta: i128, capital: bool) {
    state
        .apply_inner(&Event::Cash {
            id: id.into(),
            delta,
            residual: 0,
            capital,
        })
        .unwrap();
}
fn mark(state: &mut State, ns: u64) {
    state
        .apply_inner(&Event::OfficialMark(crate::facts::OfficialMark {
            price_atoms: 1_000_000,
            receive_ns: ns,
        }))
        .unwrap();
}

/// A withdrawal is no trading loss: 25 USDC out of a 1000 USDC session
/// whose loss limit is 10 USDC does not stop it.
#[test]
fn a_withdrawal_does_not_trip_the_loss_limit() {
    let mut s = state();
    assert_eq!(s.config.mandate.maximum_loss_product_atoms, 100_000);
    cash(&mut s, "binance:income:TRANSFER:1", -250_000, true);
    mark(&mut s, 1);
    assert!(!s.halted.contains("mark_loss_limit"), "{:?}", s.halted);
}

/// A deposit does not widen the loss limit: 9 USDC lost, 30 USDC paid
/// in, 2 USDC more lost is 11 USDC of trading loss, over the 10 USDC limit.
#[test]
fn a_deposit_does_not_widen_the_loss_limit() {
    let mut s = state();
    cash(&mut s, "binance:income:FUNDING_FEE:1", -90_000, false);
    mark(&mut s, 1);
    assert!(!s.halted.contains("mark_loss_limit"));
    cash(&mut s, "binance:income:TRANSFER:2", 300_000, true);
    cash(&mut s, "binance:income:FUNDING_FEE:3", -20_000, false);
    mark(&mut s, 2);
    assert!(s.halted.contains("mark_loss_limit"), "{:?}", s.halted);
    assert_eq!(s.ledger.capital_flow(), 300_000);
    assert_eq!(
        s.ledger.trading_wealth(1_000_000, 4).unwrap(),
        10_000_000 - 110_000
    );
}

/// A rebate stays trading income, and an id booked once as capital
/// cannot be booked again as income.
#[test]
fn rebates_count_and_the_class_of_a_cash_event_is_fixed() {
    let mut s = state();
    cash(&mut s, "binance:income:COMMISSION_REBATE:1", 5, false);
    assert_eq!(
        s.ledger.trading_wealth(1_000_000, 4).unwrap(),
        10_000_000 + 5
    );
    cash(&mut s, "binance:income:TRANSFER:1", 7, true);
    assert!(
        s.ledger
            .cash_flow("binance:income:TRANSFER:1".into(), 7, 0, false)
            .is_err()
    );
    // A capital event's residual is left out exactly: 0.00001 in at 4
    // decimals is 0 atoms plus a residual of 10^13.
    s.ledger
        .cash_flow("binance:income:TRANSFER:2".into(), 0, 10i128.pow(13), true)
        .unwrap();
    assert_eq!(
        s.ledger.trading_wealth(1_000_000, 4).unwrap(),
        10_000_000 + 5
    );
}

const HOUR_NS: u64 = 3_600_000_000_000;
const DAY_NS: u64 = 24 * HOUR_NS;

/// Pseudo-random clocks in `[low, low + span)`, deterministic.
fn clocks(low: u64, span: u64, count: usize) -> Vec<u64> {
    let mut x = 0x9E37_79B9_7F4A_7C15u64;
    (0..count)
        .map(|_| {
            x = x
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            low + (x >> 11) % span
        })
        .collect()
}

/// Review P10 (clock): a kernel clock past 2^43 ns (about 2.44 h) made
/// about one timestamp in seventeen fail the seconds/nanoseconds round
/// trip. Every clock from 3 h up to 90 d round-trips exactly (below 2^53
/// ns / 2^30, where one f64 second still separates nanoseconds).
#[test]
fn seconds_round_trip_to_the_same_nanosecond_after_three_hours() {
    for ns in clocks(3 * HOUR_NS, 87 * DAY_NS, 200_000) {
        assert_eq!(seconds_ns(ns as f64 / 1e9).ok(), Some(ns), "{ns}");
    }
}

fn delivered(ns: u64) -> crate::joint::control::Delivered {
    crate::joint::control::Delivered {
        time: ns as f64 / 1e9,
        bids: Default::default(),
        asks: Default::default(),
        reference: 1.0,
        inventory: 0,
        cash: 0.0,
        remaining: Default::default(),
        acknowledged: Default::default(),
        cumulative_fills: Default::default(),
        order_generations: Default::default(),
        terminal_orders: Default::default(),
        market_source_time: 0.0,
    }
}

/// A frame received after more than three hours (and after 200 days, where
/// two nanoseconds can share one f64 second) carries its delivered
/// observation at its own receive time.
#[test]
fn a_frame_after_three_hours_matches_its_delivery_clock() {
    let s = state();
    for low in [3 * HOUR_NS, 200 * DAY_NS] {
        for ns in clocks(low, 30 * DAY_NS, 20_000) {
            let frame = crate::input::Frame {
                run_id: "run".into(),
                identity: s.config.contract.identity.clone(),
                source: "public_book".into(),
                sequence: 1,
                receive_ns: ns,
                wall_time_ns: ns,
                exchange_time_ns: None,
                evidence_hash: "a".repeat(64),
                facts: vec![],
                delivered: Some(delivered(ns)),
                continuous: None,
            };
            frame.validate(8).unwrap_or_else(|e| panic!("{ns}: {e}"));
        }
    }
}

/// A review time that is no projection of a nanosecond (model arithmetic)
/// is due at the first clock whose projection reaches it, at any clock.
#[test]
fn a_review_time_is_due_at_the_first_clock_that_reaches_it() {
    for ns in clocks(3 * HOUR_NS, 300 * DAY_NS, 50_000) {
        let t = ns_seconds(ns) + 3.3e-10;
        let at = first_ns_at(t).unwrap();
        assert!(ns_seconds(at) >= t && ns_seconds(at - 1) < t, "{ns}");
        assert!(same_instant(ns_seconds(ns), ns));
    }
    assert!(first_ns_at(f64::NAN).is_err());
    assert!(first_ns_at(-1.0).is_err());
}
