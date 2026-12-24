use super::*;
use crate::{Environment, Venue, rest::Response};
use mm_core::{Units, contracts::*, joint::controller::Identity, rules::LimitRules};

fn binding() -> Binding {
    let contract = Contract {
        identity: Identity {
            venue: "binance".into(),
            account: "a".into(),
            instrument: "SOLUSDC".into(),
            settlement_currency: "USDC".into(),
            rules_version: 1,
            model_version: 1,
            mandate_version: 1,
        },
        limits: LimitRules {
            symbol: "SOLUSDC".into(),
            version: 1,
            units: Units {
                price_decimals: 2,
                quantity_decimals: 2,
                tick: 1,
                lot: 2,
            },
            min_price: 1,
            max_price: 0,
            min_quantity: 4,
            max_quantity: 100,
            min_notional_product_atoms: 1000,
        },
        market_limits: None,
        multiplier_numerator: 1,
        multiplier_denominator: 1,
        money_decimals: 4,
        capabilities: Capabilities {
            post_only: false,
            cancel: false,
            amend_loses_priority: false,
            reduce_only_limit: false,
            reduce_only_market: false,
        },
        account_policy: AccountPolicy {
            leverage: 1,
            margin_mode: MarginMode::Isolated,
            position_mode: PositionMode::OneWay,
            auto_add_margin: false,
        },
        maintenance: vec![],
        liquidation_fee_18: None,
        price_band: None,
    };
    Binding {
        venue: Venue::Binance,
        environment: Environment::Live,
        contract,
        deployment: "offline".into(),
    }
}

fn response(body: &str) -> Response {
    let mut r = Response {
        complete: true,
        status: 200,
        body: body.as_bytes().to_vec(),
        retry_after_seconds: None,
        counters: Default::default(),
        derived: None,
    };
    r.derive(None);
    r
}

#[test]
fn lite_and_full_share_identity_and_only_full_supplies_fee() {
    let b = binding();
    let parse = |raw: &str| {
        decode(
            &b,
            &serde_json::from_str(raw).unwrap(),
            raw,
            crate::hash(raw.as_bytes()),
        )
        .unwrap()
    };
    let lite = parse(
        r#"{"e":"TRADE_LITE","s":"SOLUSDC","c":"a","i":3,"S":"BUY","T":99,"t":42,"l":"1","L":"20","m":true}"#,
    );
    let full = parse(
        r#"{"e":"ORDER_TRADE_UPDATE","o":{"s":"SOLUSDC","ps":"BOTH","x":"TRADE","X":"FILLED","q":"1","z":"1","p":"20","c":"a","i":3,"S":"BUY","T":99,"t":42,"l":"1","L":"20","m":true,"n":"0.01","N":"USDC"}}"#,
    );
    let a = &lite.fills[0];
    let f = &full.fills[0];
    assert!(lite.orders.is_empty());
    assert!(full.orders[0].terminal);
    assert_eq!((a.side, a.quantity, a.price, a.fee), (1, 100, 2000, None));
    assert_eq!(
        (f.side, f.quantity, f.price, f.fee),
        (1, 100, 2000, Some(100))
    );
    let key = trade_identity(&b, &f.symbol, &f.external_id).unwrap();
    assert_eq!(key, trade_identity(&b, &a.symbol, &a.external_id).unwrap());
    assert_eq!(
        key.0,
        u64::from_str_radix(&crate::hash(key.1.as_bytes())[..16], 16).unwrap()
    );
}

#[test]
fn active_snapshot_rejects_duplicates_terminal_foreign_and_missing_rows() {
    let b = binding();
    let read = |raw: &str| crate::reconcile::open_orders(&b, &response(raw));
    let row = r#"{"symbol":"SOLUSDC","positionSide":"BOTH","orderId":8,"status":"NEW","side":"BUY","origQty":"1","executedQty":"0","price":"20"}"#;
    assert_eq!(read(&format!("[{row}]")).unwrap().len(), 1);
    assert!(read("[]").unwrap().is_empty());
    assert!(read("{}").is_err());
    assert!(read(&format!("[{row},{row}]")).is_err());
    assert!(read(&format!("[{row}]").replace("NEW", "CANCELED")).is_err());
    assert!(read(&format!("[{row}]").replace("SOLUSDC", "ETHUSDC")).is_err());
}

#[test]
fn failed_page_leaves_no_partial_history_and_overlap_is_booked_once() {
    use crate::binance_history::{Kind, Pager};
    let mut pager = Pager::new(binding(), Kind::Cash, 1, 5).unwrap();
    let row = r#"{"time":2,"incomeType":"TRANSFER","tranId":7,"income":"1"}"#;
    let conflict = row.replace(r#""1""#, r#""2""#);
    let before = serde_json::to_vec(&pager).unwrap();
    assert!(
        pager
            .accept(&response(&format!("[{row},{conflict}]")))
            .is_err()
    );
    assert_eq!(serde_json::to_vec(&pager).unwrap(), before);
    let page = format!(
        "[{}]",
        vec![row; crate::binance_history::HISTORY_PAGE_ROWS].join(",")
    );
    assert_eq!(pager.accept(&response(&page)).unwrap().len(), 1);
    assert!(!pager.complete);
    let before = serde_json::to_vec(&pager).unwrap();
    assert!(pager.accept(&response(&format!("[{conflict}]"))).is_err());
    assert_eq!(serde_json::to_vec(&pager).unwrap(), before);
    assert!(
        pager
            .accept(&response(&format!("[{row}]")))
            .unwrap()
            .is_empty()
    );
    assert!(pager.accept(&response("[]")).unwrap().is_empty());
    assert!(pager.complete);
    assert_eq!(pager.pages, 3);
}

#[test]
fn history_cursors_are_scoped_and_missing_overlap_cannot_finish_funding() {
    use crate::binance_history::{FundingPager, HISTORY_PAGE_ROWS, Kind, Pager};
    for (kind, key, cursor) in [
        (Kind::Fills, "id", "fromId"),
        (Kind::Orders, "orderId", "orderId"),
    ] {
        let mut pager = Pager::new(binding(), kind, 1, 5).unwrap();
        let rows: Vec<_> = (1..=HISTORY_PAGE_ROWS)
            .map(|id| serde_json::json!({"symbol":"SOLUSDC","time":2,(key):id}))
            .collect();
        pager
            .accept(&response(&serde_json::to_string(&rows).unwrap()))
            .unwrap();
        let p = pager.request().unwrap().parameters;
        assert_eq!(p[cursor], (HISTORY_PAGE_ROWS + 1).to_string());
        assert!(!p.contains_key("startTime"));
        assert!(
            pager
                .accept(&response(&serde_json::to_string(&rows).unwrap()))
                .is_err()
        );
        assert_eq!(pager.pages, 1);
    }
    let mut pager = FundingPager::new("SOLUSDC".into(), 1, 5).unwrap();
    let row = r#"{"symbol":"SOLUSDC","fundingTime":2,"rateType":"Regular","fundingRate":"0.0001","markPrice":"20"}"#;
    pager
        .accept(&response(&format!(
            "[{}]",
            vec![row; HISTORY_PAGE_ROWS].join(",")
        )))
        .unwrap();
    assert!(!pager.complete);
    let before = serde_json::to_vec(&pager).unwrap();
    let mut pager: FundingPager = serde_json::from_slice(&before).unwrap();
    assert!(pager.accept(&response("[]")).is_err());
    assert_eq!(serde_json::to_vec(&pager).unwrap(), before);
    pager.accept(&response(&format!("[{row}]"))).unwrap();
    assert_eq!(pager.history().regular.unwrap().settlements, 1);
    assert!(pager.complete);
}

#[test]
fn account_controls_require_positive_evidence() {
    use crate::binance_account::*;
    let b = binding();
    assert!(
        account_mode(
            &b,
            &response(r#"{"canTrade":true,"dualSidePosition":false,"multiAssetsMargin":false}"#)
        )
        .is_ok()
    );
    assert!(account_mode(&b, &response(r#"{"canTrade":true}"#)).is_err());
    assert!(validated_position(&b, &response("[]")).unwrap().is_none());
    assert!(
        validated_position(&b, &response(r#"[{"symbol":"ETHUSDC","positionAmt":"1"}]"#)).is_err()
    );
    assert!(
        validated_position(
            &b,
            &response(r#"[{"symbol":"SOLUSDC","positionSide":"LONG","marginAsset":"USDC"}]"#)
        )
        .is_err()
    );
    assert!(
        api_trading_status(&response(
            r#"{"indicators":{"ACCOUNT":[{"isLocked":true}]}}"#
        ))
        .unwrap()
    );
    assert!(api_trading_status(&response(r#"{"indicators":{"ACCOUNT":[{}]}}"#)).is_err());
}

#[test]
fn tls_reconnect_shares_configuration() {
    let a = crate::network::tls_config().unwrap();
    let b = crate::network::tls_config().unwrap();
    assert!(std::sync::Arc::ptr_eq(&a, &b));
}
