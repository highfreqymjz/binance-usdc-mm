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

/// The example BTCUSDC book at 100000.0 / 100000.5 (tick 0.5), maker
/// `maker` and taker 4 bp, the default 0.1 bp margin, inventory `position`.
fn gated(maker: i64, position: i64) -> State {
    let mut s = state();
    let fees = s.config.contract.fee_schedule.as_mut().unwrap();
    fees.maker_fee_millibp = maker;
    fees.taker_fee_millibp = 4_000;
    s.book.bids = [(1_000_000i64, 10i64)].into_iter().collect();
    s.book.asks = [(1_000_005i64, 10i64)].into_iter().collect();
    s.ledger.position = position;
    s
}
fn post(side: i8, price: i64, lots: i64) -> Action {
    Action::Post {
        key: crate::joint::market::OrderKey {
            id: 1,
            generation: 1,
        },
        side,
        price,
        lots,
    }
}

/// Review P10 (fee gate): a passive sell at the ask that reduces a long
/// pays one maker fee, not a round trip, and beats exiting at the bid
/// (half spread plus taker fee). Maker 0 (Binance USDC), a 2 bp maker
/// (Kraken) and a rebate all admit it; the same sell opening a short does
/// not pass the round-trip gate, nor one larger than the long.
#[test]
fn a_passive_reduce_pays_its_own_leg_not_a_round_trip() {
    for maker in [0, 2_000, -500] {
        let s = gated(maker, 2);
        s.fee_gate(&post(-1, 200_001, 2))
            .unwrap_or_else(|e| panic!("maker {maker}: {e}"));
        // Bigger than the inventory: may open a short, round-trip gate,
        // which a one-tick spread fails unless a rebate beats the margin.
        assert_eq!(
            s.fee_gate(&post(-1, 200_001, 3)).is_ok(),
            maker + 100 < 0,
            "{maker}"
        );
        // Through the bid: not passive.
        assert!(s.fee_gate(&post(-1, 200_000, 1)).is_err(), "{maker}");
    }
    let flat = gated(0, 0);
    assert!(flat.fee_gate(&post(-1, 200_001, 1)).is_err());
    // A buy adds to the long: the round-trip gate as before.
    assert!(gated(0, 2).fee_gate(&post(1, 200_000, 1)).is_err());
}

fn health(equity: i128, position_equity: Option<i128>) -> AccountHealth {
    AccountHealth {
        observed_ns: 1,
        valid_until_ns: 2,
        mark_price: 1_000_000,
        equity,
        free_margin: equity,
        position_equity,
        reconciled_position: 0,
        facts_version: 1,
        public_valid_until_ns: 2,
        private_valid_until_ns: 2,
        strategy_valid_until_ns: 2,
        transport_valid_until_ns: 2,
        book_epoch: 1,
        book_sequence: 1,
    }
}

/// Review P10 (isolated margin): Binance liquidates an isolated position
/// on its own isolated wallet plus unrealized PnL, not on the account's
/// margin balance. A 1 BTC long at 100000.0 (example contract: 10% initial,
/// 1% maintenance, 1% exit reserve) in a much larger account is unsound
/// once its own equity is below maintenance plus the exit reserve, and
/// sound at the initial margin it opened with.
#[test]
fn an_isolated_position_is_judged_on_its_own_equity() {
    let s = state();
    let notional = s.config.contract.notional(1_000_000, 1_000).unwrap();
    let maintenance_and_exit = s.config.contract.maintenance_and_exit(notional).unwrap();
    let initial_and_exit = s.config.contract.required_margin(notional).unwrap();
    assert!(maintenance_and_exit < initial_and_exit);
    // The account's margin balance is large; the isolated position's own
    // equity is just below maintenance and exit: not sound.
    let account = 100 * initial_and_exit;
    let h = health(account, Some(maintenance_and_exit - 1));
    assert_eq!(
        s.position_margin(&h, notional).unwrap(),
        (maintenance_and_exit - 1, maintenance_and_exit)
    );
    // At the initial margin it is sound, though below initial + exit.
    let h = health(account, Some(initial_and_exit - notional / 100));
    let (own, needed) = s.position_margin(&h, notional).unwrap();
    assert!(own >= needed);
    // Cross margin (no position equity): the account equity, as before.
    let h = health(account, None);
    assert_eq!(
        s.position_margin(&h, notional).unwrap(),
        (account, initial_and_exit)
    );
}

fn deadman(
    countdown_ms: u64,
    delivery_budget_ms: u64,
    interval: Option<u64>,
) -> crate::safety::Policy {
    crate::safety::Policy {
        provenance: "test".into(),
        health_ttl_ms: 1_000,
        countdown_ms,
        delivery_budget_ms,
        renewal_interval_ms: interval,
    }
}
/// When the last renewal that can still save the countdown is confirmed:
/// a lost renewal holds the next one back for a whole delivery budget, so
/// attempts follow each other by max(interval, budget).
fn last_confirmed_ms(p: &crate::safety::Policy) -> u64 {
    let interval = p.renewal_interval_ms();
    interval
        + crate::safety::RENEWALS_MAY_BE_LOST * interval.max(p.delivery_budget_ms)
        + p.delivery_budget_ms
}

/// Review P10 (deadman): with a delivery budget longer than the renewal
/// interval, the check (L+1)*interval + budget <= countdown passed
/// although the third attempt could be confirmed only after the countdown
/// (1000/300: sent at 833, confirmed by 1133). The default interval and
/// the check now follow the schedule.
#[test]
fn renewals_survive_two_losses_when_the_budget_exceeds_the_interval() {
    for (countdown, budget) in [(1_000, 300), (5_000, 1_500), (10_000, 100), (10_000, 500)] {
        let p = deadman(countdown, budget, None);
        if p.validate().is_ok() {
            assert!(last_confirmed_ms(&p) <= countdown, "{countdown}/{budget}");
        }
        // Every explicit interval that validates survives two losses.
        for interval in 1..countdown {
            let p = deadman(countdown, budget, Some(interval));
            if p.validate().is_ok() {
                assert!(
                    last_confirmed_ms(&p) <= countdown,
                    "{countdown}/{budget}/{interval}"
                );
            }
        }
    }
    // 1000/300 still has a schedule that works: 100, then 400, 700, 1000.
    assert!(deadman(1_000, 300, None).validate().is_ok());
    assert_eq!(deadman(1_000, 300, None).renewal_interval_ms(), 100);
    // The repository's configurations keep their intervals.
    assert_eq!(deadman(10_000, 100, None).renewal_interval_ms(), 3_300);
}
