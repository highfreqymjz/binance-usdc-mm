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
