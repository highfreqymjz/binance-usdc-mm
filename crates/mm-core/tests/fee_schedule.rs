use mm_core::contracts::{
    FeeSchedule, half_spread_covers_maker_fee, minimum_profitable_passive_spread_ticks,
};
use serde_json::json;

fn schedule() -> FeeSchedule {
    FeeSchedule {
        venue: "kraken".into(),
        instrument: "PF_XBTUSD".into(),
        account: "test".into(),
        source: "synthetic-only".into(),
        version: 1,
        effective_ms: 1,
        expires_ms: Some(100),
        maker_fee_millibp: -300,
        taker_fee_millibp: 1750,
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
        "venue": "kraken", "instrument": "PF_XBTUSD", "account": "test",
        "source": "synthetic-only", "version": 1, "effective_ms": 1, "expires_ms": 100,
        "fee_currency": "USD", "eligible": true, "rounding_scale": 8
    });
    for (key, rate) in rates.as_object().unwrap() {
        value[key] = rate.clone();
    }
    serde_json::from_value(value)
}

#[test]
fn legacy_whole_basis_point_json_still_reads_exactly() {
    let legacy = wire(json!({"maker_fee_bp": -1, "taker_fee_bp": 5})).unwrap();
    assert_eq!(legacy.maker_fee_millibp, -1_000);
    assert_eq!(legacy.taker_fee_millibp, 5_000);
    legacy.validate().unwrap();
    // Written back in the new unit only, and stable across a round trip.
    let written = serde_json::to_value(&legacy).unwrap();
    assert_eq!(written["maker_fee_millibp"], json!(-1_000));
    assert!(written.get("maker_fee_bp").is_none());
    assert_eq!(
        serde_json::from_value::<FeeSchedule>(written).unwrap(),
        legacy
    );
    // An absent expiry still means "no fixed expiry", as before the wire type.
    let mut open_ended = serde_json::to_value(&legacy).unwrap();
    open_ended.as_object_mut().unwrap().remove("expires_ms");
    let open_ended: FeeSchedule = serde_json::from_value(open_ended).unwrap();
    assert_eq!(open_ended.expires_ms, None);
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
        json!({"maker_fee_bp": 2, "maker_fee_millibp": 2_000, "taker_fee_bp": 5}),
        json!({"maker_fee_bp": 2, "taker_fee_bp": 5, "taker_fee_millibp": 5_000}),
        json!({"taker_fee_bp": 5}),
        json!({"maker_fee_millibp": 2_000}),
        // A float would silently round; fractional bp must use millibp.
        json!({"maker_fee_bp": 1.75, "taker_fee_bp": 5}),
        json!({"maker_fee_millibp": 1750.5, "taker_fee_millibp": 5_000}),
        json!({"maker_fee_bp": i64::MAX, "taker_fee_bp": 5}),
        json!({"maker_fee_bp": 2, "taker_fee_bp": 5, "maker_fee": 2}),
    ] {
        assert!(wire(rates.clone()).is_err(), "accepted {rates}");
    }
}

/// Independent statement of the gate: profit of buying at `bid` and selling
/// `spread` ticks higher, scaled by 10^7, after the maker fee on both legs.
fn round_trip_profit(fee: i64, tick: i64, bid: i64, spread: i64) -> i128 {
    let (fee, bid) = (i128::from(fee), i128::from(bid));
    let ask = bid + i128::from(spread) * i128::from(tick);
    (ask - bid) * 10_000_000 - fee * (ask + bid)
}

#[test]
fn minimum_profitable_spread_matches_exact_round_trip() {
    // PF_XBTUSD-like: tick 0.5 at one price decimal, bid 100000.0.
    let (tick, bid) = (5, 1_000_000);
    // 2 bp per leg costs ~40.0 per unit; 81 ticks (40.5) is the first spread whose
    // gain exceeds the fee, which itself grows with the higher ask.
    assert_eq!(
        minimum_profitable_passive_spread_ticks(2_000, tick, bid).unwrap(),
        81
    );
    assert_eq!(
        minimum_profitable_passive_spread_ticks(1_750, tick, bid).unwrap(),
        71
    );
    assert_eq!(
        minimum_profitable_passive_spread_ticks(750, tick, bid).unwrap(),
        31
    );
    // Zero fee or a rebate: any one-tick spread is enough.
    assert_eq!(
        minimum_profitable_passive_spread_ticks(0, tick, bid).unwrap(),
        1
    );
    assert_eq!(
        minimum_profitable_passive_spread_ticks(-300, tick, bid).unwrap(),
        1
    );
    for fee in [-300, 0, 1, 750, 1_250, 1_750, 2_000, 5_000, 9_999_999] {
        // The extreme rate needs more ticks than i64 holds at the extreme price.
        let top = if fee == 9_999_999 { 1 << 30 } else { i64::MAX };
        for (tick, bid) in [(5, 1_000_000), (1, 1), (1, 37), (25, 3_000_125), (1, top)] {
            let minimum = minimum_profitable_passive_spread_ticks(fee, tick, bid).unwrap();
            assert!(round_trip_profit(fee, tick, bid, minimum) > 0);
            assert!(half_spread_covers_maker_fee(fee, tick, bid, minimum).unwrap());
            if minimum > 1 {
                assert!(round_trip_profit(fee, tick, bid, minimum - 1) <= 0);
                assert!(!half_spread_covers_maker_fee(fee, tick, bid, minimum - 1).unwrap());
            }
        }
    }
}

#[test]
fn break_even_spread_is_not_profitable() {
    // fee 1 bp, bid 9999, tick 1: two ticks earn exactly the fee 2*(9999+10001)/10^4.
    assert_eq!(round_trip_profit(1_000, 1, 9_999, 2), 0);
    assert!(!half_spread_covers_maker_fee(1_000, 1, 9_999, 2).unwrap());
    assert_eq!(
        minimum_profitable_passive_spread_ticks(1_000, 1, 9_999).unwrap(),
        3
    );
}

#[test]
fn spread_gate_rejects_invalid_operands() {
    assert!(minimum_profitable_passive_spread_ticks(2_000, 0, 100).is_err());
    assert!(minimum_profitable_passive_spread_ticks(2_000, 1, 0).is_err());
    assert!(minimum_profitable_passive_spread_ticks(10_000_000, 1, 100).is_err());
    assert!(minimum_profitable_passive_spread_ticks(-10_000_000, 1, 100).is_err());
    assert!(half_spread_covers_maker_fee(2_000, 1, 100, 0).is_err());
    // Results that do not fit are errors, never wrapped values.
    assert!(minimum_profitable_passive_spread_ticks(9_999_999, 1, i64::MAX).is_err());
    assert!(half_spread_covers_maker_fee(0, i64::MAX, i64::MAX, i64::MAX).is_err());
}
