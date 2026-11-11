use mm_core::contracts::{Contract, FeeSchedule};
use serde_json::{Value, json};

fn contract_json(fee_schedule: Value) -> Value {
    json!({
        "identity": {
            "venue": "kraken", "account": "test", "instrument": "PF_XBTUSD",
            "settlement_currency": "USD", "rules_version": 1, "model_version": 1,
            "mandate_version": 1
        },
        "limits": {
            "symbol": "PF_XBTUSD", "version": 1,
            "units": {"price_decimals": 1, "quantity_decimals": 4, "tick": 5, "lot": 1},
            "min_price": 5, "max_price": 0, "min_quantity": 1, "max_quantity": 100000,
            "min_notional_product_atoms": 0
        },
        "market_limits": null,
        "multiplier_numerator": 1, "multiplier_denominator": 1, "money_decimals": 5,
        "capabilities": {
            "post_only": true, "cancel": true, "amend_loses_priority": true,
            "reduce_only_limit": true, "reduce_only_market": false
        },
        "initial_margin_numerator": 1, "initial_margin_denominator": 10,
        "maintenance": [{
            "floor": 0, "cap": 1000000000000000000u64, "rate_numerator": 1,
            "rate_denominator": 100, "cumulative": 0
        }],
        "exit_reserve_numerator": 1, "exit_reserve_denominator": 100,
        "fee_schedule": fee_schedule
    })
}

/// Legacy whole-basis-point wire form, as written before fractional rates.
fn legacy_schedule_json() -> Value {
    json!({
        "venue": "kraken", "instrument": "PF_XBTUSD", "account": "test",
        "source": "synthetic-only", "version": 1, "effective_ms": 1, "expires_ms": 100,
        "maker_fee_bp": 2, "taker_fee_bp": 5, "fee_currency": "USD", "eligible": true,
        "rounding_scale": 8
    })
}

fn contract(fee_schedule: Value) -> Contract {
    serde_json::from_value(contract_json(fee_schedule)).unwrap()
}

#[test]
fn contract_accepts_matching_fee_schedule() {
    contract(Value::Null).validate().unwrap();
    contract(legacy_schedule_json()).validate().unwrap();
}

#[test]
fn contract_rejects_fee_schedule_for_another_product_or_account() {
    for (field, other) in [
        ("venue", "binance"),
        ("instrument", "PF_ETHUSD"),
        ("account", "other"),
        ("fee_currency", "BNB"),
    ] {
        let mut schedule = legacy_schedule_json();
        schedule[field] = json!(other);
        assert!(
            contract(schedule).validate().is_err(),
            "contract accepted a fee schedule with foreign {field}"
        );
    }
}

#[test]
fn contract_rejects_invalid_fee_schedule() {
    let mut schedule = legacy_schedule_json();
    schedule["version"] = json!(0);
    assert!(contract(schedule).validate().is_err());
}

#[test]
fn fractional_and_negative_rates_are_representable() {
    // Kraken Pro futures tiers: 0.0175%, 0.0125%, 0.0075%, -0.003%.
    for milli_bp in [1750, 1250, 750, -300] {
        let mut schedule = legacy_schedule_json();
        let fields = schedule.as_object_mut().unwrap();
        fields.remove("maker_fee_bp");
        fields.remove("taker_fee_bp");
        fields.insert("maker_fee_millibp".into(), json!(milli_bp));
        fields.insert("taker_fee_millibp".into(), json!(1750));
        let parsed: FeeSchedule = serde_json::from_value(schedule).unwrap();
        parsed.validate().unwrap();
    }
}
