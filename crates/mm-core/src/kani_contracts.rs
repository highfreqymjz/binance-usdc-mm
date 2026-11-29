use crate::{joint::controller::Identity, orders::Order, request_budget::Usage};

#[kani::proof]
#[kani::unwind(4)]
fn repeated_exchange_reports_apply_one_fill() {
    let quantity: i64 = kani::any();
    kani::assume((1..=2).contains(&quantity));
    let trade_id: u64 = kani::any();
    let mut order = Order::new(1, 2).unwrap();

    assert_eq!(order.fill(trade_id, quantity), Ok(quantity));
    assert_eq!(order.fill(trade_id, quantity), Ok(0));
    assert_eq!(order.filled, quantity);
}

#[kani::proof]
#[kani::unwind(4)]
fn conflicting_duplicate_fill_does_not_change_quantity() {
    let mut order = Order::new(-1, 2).unwrap();
    assert_eq!(order.fill(7, 1), Ok(-1));
    assert!(order.fill(7, 2).is_err());
    assert_eq!(order.filled, 1);
}

#[kani::proof]
fn request_usage_addition_never_wraps() {
    let usage: Usage = kani::any();
    match usage.upper_bound() {
        Ok(total) => {
            assert!(total >= usage.observed);
            assert!(total >= usage.attempted);
            assert!(total >= usage.reserved);
        }
        Err(_) => assert!(
            usage.observed.checked_add(usage.attempted).is_none()
                || usage
                    .observed
                    .checked_add(usage.attempted)
                    .and_then(|n| n.checked_add(usage.reserved))
                    .is_none()
        ),
    }
}

#[kani::proof]
fn identity_comparison_ignores_only_model_version() {
    let venue: u64 = kani::any();
    let rules: u64 = kani::any();
    let mandate: u64 = kani::any();
    let a = Identity {
        venue: format!("venue-{venue}"),
        account: "account".into(),
        instrument: "instrument".into(),
        reference_market: None,
        settlement_currency: "USDC".into(),
        rules_version: rules,
        model_version: 0,
        mandate_version: mandate,
    };
    let mut b = a.clone();
    b.model_version = u64::MAX;
    assert!(a.same_market_rules(&b));
    b.mandate_version = mandate.wrapping_add(1);
    assert!(!a.same_market_rules(&b));
}
