use mm_core::contracts::FeeSchedule;
use serde_json::json;

fn schedule() -> FeeSchedule {
    FeeSchedule {
        venue: "binance".into(),
        instrument: "BTCUSDC".into(),
        account: "test".into(),
        source: "synthetic-only".into(),
        version: 1,
        effective_ms: 1,
        expires_ms: Some(100),
        maker_fee_millibp: -300,
        taker_fee_millibp: 1750,
        fee_currency: "USDC".into(),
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
    for maker in [i64::MIN, i64::MAX, -10_000_001, 10_000_001] {
        let mut s = schedule();
        s.maker_fee_millibp = maker;
        assert!(s.validate().is_err());
    }
    for taker in [i64::MIN, -1, 10_000_001, i64::MAX] {
        let mut s = schedule();
        s.taker_fee_millibp = taker;
        assert!(s.validate().is_err());
    }
}

fn wire(rates: serde_json::Value) -> serde_json::Result<FeeSchedule> {
    let mut value = json!({
        "venue": "binance", "instrument": "BTCUSDC", "account": "test",
        "source": "synthetic-only", "version": 1, "effective_ms": 1, "expires_ms": 100,
        "fee_currency": "USDC", "eligible": true, "rounding_scale": 8
    });
    for (key, rate) in rates.as_object().unwrap() {
        value[key] = rate.clone();
    }
    serde_json::from_value(value)
}

#[test]
fn fee_rates_require_the_canonical_millibp_unit() {
    let canonical = wire(json!({"maker_fee_millibp": 0, "taker_fee_millibp": 5_000})).unwrap();
    canonical.validate().unwrap();
    let written = serde_json::to_value(&canonical).unwrap();
    assert_eq!(written["maker_fee_millibp"], json!(0));
    assert!(written.get("maker_fee_bp").is_none());
    assert_eq!(
        serde_json::from_value::<FeeSchedule>(written).unwrap(),
        canonical
    );
    assert!(wire(json!({"maker_fee_bp": 0, "taker_fee_bp": 5})).is_err());
}

#[test]
fn fractional_tiers_are_exact_integers() {
    // 1.75 / 1.25 / 0.75 / -0.3 bp.
    for maker in [1_750, 1_250, 750, -300] {
        let s = wire(json!({"maker_fee_millibp": maker, "taker_fee_millibp": 1_350})).unwrap();
        s.validate().unwrap();
        assert_eq!(s.maker_fee_millibp, maker);
    }
}

#[test]
fn ambiguous_missing_or_inexact_rates_are_rejected() {
    for rates in [
        json!({"maker_fee_bp": 2, "maker_fee_millibp": 2_000, "taker_fee_millibp": 5_000}),
        json!({"maker_fee_millibp": 2_000}),
        json!({"maker_fee_millibp": 2_000}),
        // A float would silently round; fractional bp must use millibp.
        json!({"maker_fee_millibp": 1750.5, "taker_fee_millibp": 5_000}),
        json!({"maker_fee_millibp": i64::MAX, "taker_fee_millibp": 5_000}),
        json!({"maker_fee_millibp": 2_000, "taker_fee_millibp": 5_000, "maker_fee": 2}),
    ] {
        // Refused when read, or by the validation every contract runs.
        let admitted = wire(rates.clone())
            .map_err(|e| e.to_string())
            .and_then(|s| s.validate());
        assert!(admitted.is_err(), "accepted {rates}");
    }
}
