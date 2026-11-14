//! A release's support domain is bounded and inside the contract rules and
//! the value domain. Synthetic example release only.
use mm_core::contracts::ReleaseBuild;

fn example() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../archive/kraken/examples/release-build-kraken.json"
    ))
    .unwrap()
}
fn build(json: serde_json::Value) -> mm_core::Result<mm_core::contracts::ModelRelease> {
    serde_json::from_value::<ReleaseBuild>(json)
        .map_err(|e| e.to_string())?
        .build()
}

#[test]
fn the_example_support_is_accepted() {
    build(example()).unwrap();
}

#[test]
fn unbounded_support_values_are_refused() {
    for field in [
        "maximum_spread_ticks",
        "maximum_order_lots",
        "maximum_inventory_lots",
        "maximum_reference",
        "maximum_official_mark",
    ] {
        let mut json = example();
        json["support"][field] = serde_json::json!(i64::MAX);
        let refused = build(json).unwrap_err();
        assert!(
            refused.contains("unbounded") || refused.contains("contract"),
            "{field}: {refused}"
        );
    }
}

#[test]
fn order_sizes_beyond_the_contract_maximum_are_refused() {
    let mut json = example();
    let maximum = json["program"]["contract"]["limits"]["max_quantity"]
        .as_i64()
        .unwrap();
    json["support"]["maximum_order_lots"] = serde_json::json!(maximum + 1);
    assert!(build(json).unwrap_err().contains("order size"));
}

/// Independent review test: the bound is 2^53 (exact in f64), not just
/// "below i64::MAX". Synthetic example release.
#[test]
fn a_support_value_just_above_two_to_the_53_is_refused_as_unbounded() {
    let mut json = example();
    json["support"]["maximum_spread_ticks"] = serde_json::json!((1i64 << 53) + 1);
    let refused = build(json).unwrap_err();
    assert!(refused.contains("unbounded"), "{refused}");
}
