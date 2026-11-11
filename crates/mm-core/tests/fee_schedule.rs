use mm_core::contracts::FeeSchedule;

fn schedule() -> FeeSchedule {
    FeeSchedule {
        venue: "kraken".into(),
        instrument: "PF_XBTUSD".into(),
        account: "test".into(),
        source: "synthetic-only".into(),
        version: 1,
        effective_ms: 1,
        expires_ms: Some(100),
        maker_fee_bp: -1,
        taker_fee_bp: 5,
        fee_currency: "USD".into(),
        eligible: true,
        rounding_scale: 8,
    }
}

#[test]
fn actual_maker_rebate_is_a_valid_signed_fee() {
    let s = schedule();
    s.validate().unwrap();
    assert!(s.usable_at(2));
    assert!(!s.usable_at(100));
}

#[test]
fn unsupported_or_overflowing_fee_rates_are_rejected() {
    for maker in [i64::MIN, i64::MAX, -10_001, 10_001] {
        let mut s = schedule();
        s.maker_fee_bp = maker;
        assert!(s.validate().is_err());
    }
    for taker in [i64::MIN, -1, 10_001, i64::MAX] {
        let mut s = schedule();
        s.taker_fee_bp = taker;
        assert!(s.validate().is_err());
    }
}
