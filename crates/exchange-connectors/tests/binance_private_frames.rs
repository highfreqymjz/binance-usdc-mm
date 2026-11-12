//! Binance USDⓈ-M user-data and account examples from the official
//! documentation (fixtures/binance/README.md). Offline: no network, no
//! credentials. Documentation samples only; not verified against the venue.
use exchange_connectors::{execution::Binding, history_facts, private, reconcile, stream};
use serde_json::{Value, json};

macro_rules! fixture {
    ($name:literal) => {
        include_str!(concat!("fixtures/binance/", $name, ".json"))
    };
}

fn binding() -> Binding {
    let v: Value =
        serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
    serde_json::from_value(v["binding"].clone()).unwrap()
}

/// The documented ORDER_TRADE_UPDATE on the bound symbol and client id.
fn order_update(b: &Binding) -> Value {
    let mut v: Value = serde_json::from_str(fixture!("ORDER_TRADE_UPDATE")).unwrap();
    v["o"]["s"] = json!("BTCUSDC");
    v["o"]["c"] = json!(b.client_id(7).unwrap());
    v
}

#[test]
fn listen_key_expiry_ends_the_private_subscription() {
    let raw: Value = serde_json::from_str(fixture!("listenKeyExpired")).unwrap();
    assert!(stream::subscription_ended(&raw));
    assert!(stream::subscription_ended(
        &json!({"stream": "x", "data": raw})
    ));
    assert!(!stream::subscription_ended(
        &serde_json::from_str(fixture!("ORDER_TRADE_UPDATE")).unwrap()
    ));
}

#[test]
fn documented_order_update_is_refused_outside_one_way_mode() {
    let b = binding();
    // As documented: another symbol.
    assert!(private::decode(&b, fixture!("ORDER_TRADE_UPDATE").as_bytes()).is_err());
    // On our symbol, the example's `ps` LONG is a hedge-mode order.
    let v = order_update(&b);
    assert_eq!(v["o"]["ps"], "LONG");
    let error = private::decode(&b, &serde_json::to_vec(&v).unwrap())
        .err()
        .unwrap();
    assert!(error.contains("one-way"), "{error}");
}

#[test]
fn documented_order_update_in_one_way_mode_yields_order_and_fill() {
    let b = binding();
    let mut v = order_update(&b);
    v["o"]["ps"] = json!("BOTH");
    // The documented example is a NEW conditional order: no execution.
    let new = private::decode(&b, &serde_json::to_vec(&v).unwrap()).unwrap();
    assert!(new.fills.is_empty());
    assert_eq!(new.orders.len(), 1);
    assert_eq!(new.orders[0].exchange_order_id, "8886774");
    assert_eq!((new.orders[0].side, new.orders[0].total), (-1, 1));
    assert!(!new.orders[0].terminal);
    // The same event as a TRADE execution (values ours, fields documented).
    v["o"]["x"] = json!("TRADE");
    v["o"]["X"] = json!("FILLED");
    v["o"]["l"] = json!("0.001");
    v["o"]["z"] = json!("0.001");
    v["o"]["L"] = json!("7103.0");
    v["o"]["t"] = json!(123456);
    v["o"]["N"] = json!("USDC");
    v["o"]["n"] = json!("0.0028");
    let trade = private::decode(&b, &serde_json::to_vec(&v).unwrap()).unwrap();
    let [fill] = trade.fills.as_slice() else {
        panic!("expected one fill")
    };
    assert_eq!(fill.external_id, "123456");
    assert_eq!((fill.quantity, fill.price, fill.fee), (1, 71030, Some(28)));
    assert!(trade.orders[0].terminal);
    // Stream and REST name the same execution identically (tradeId dedupe).
    assert_eq!(
        private::trade_identity(&b, "BTCUSDC", "123456").unwrap(),
        private::trade_identity(&b, "BTCUSDC", &fill.external_id).unwrap()
    );
}

#[test]
fn documented_new_order_reply_is_refused_outside_one_way_mode() {
    let b = binding();
    let mut v: Value = serde_json::from_str(fixture!("newOrder")).unwrap();
    v["symbol"] = json!("BTCUSDC");
    v["clientOrderId"] = json!(b.client_id(7).unwrap());
    v["price"] = json!("100.0");
    v["origQty"] = json!("0.010");
    // positionSide SHORT, as documented.
    assert!(reconcile::order_status(&b, &serde_json::to_vec(&v).unwrap()).is_err());
    v["positionSide"] = json!("BOTH");
    let [order] = reconcile::order_status(&b, &serde_json::to_vec(&v).unwrap())
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!((order.side, order.total, order.filled), (1, 10, 0));
    assert!(!order.terminal);
}

/// Position-Information-V3, the documented one-way example with our symbol
/// and margin asset (BTCUSDC, USDC); amounts as documented.
fn position_risk(symbol: &str) -> Vec<u8> {
    let mut v: Value = serde_json::from_str(fixture!("positionRisk_v3_one_way")).unwrap();
    v[0]["symbol"] = json!(symbol);
    v[0]["marginAsset"] = json!("USDC");
    serde_json::to_vec(&v).unwrap()
}

/// Account-Information-V3, the documented single-asset example. Its one
/// position row (BTCUSDT 1.000) becomes ours with the position-risk amount.
fn account_v3(position: &str) -> Value {
    let mut v: Value = serde_json::from_str(fixture!("account_v3_single_asset")).unwrap();
    v["positions"][0]["symbol"] = json!("BTCUSDC");
    v["positions"][0]["positionAmt"] = json!(position);
    v
}

#[test]
fn account_cash_is_the_settlement_wallet_not_the_isolated_wallet() {
    let b = binding();
    let account = serde_json::to_vec(&account_v3("30")).unwrap();
    let o = exchange_connectors::account::decode(&b, &account, &position_risk("BTCUSDC")).unwrap();
    assert_eq!(o.position, 30_000);
    // USDC walletBalance 103.12345678 to 4 decimals: 103.1235, one atom off.
    assert_eq!(o.wallet, 1_031_235);
    // Minus 30 x 0.385 entry = 11.55; the documented isolatedWallet is "0".
    assert_eq!(o.equivalent_cash, 1_031_235 - 115_500);
    assert_eq!(o.equivalent_cash_tolerance, 1 + 2);
    // marginBalance rounded down; availableBalance (126.72...) capped at it.
    assert_eq!((o.equity, o.free_margin), (1_031_234, 1_031_234));
    // No settlement asset, or two rows of it: refused.
    for assets in [
        json!([]),
        json!([{"asset": "USDC", "walletBalance": "1", "marginBalance": "1", "availableBalance": "1"},
               {"asset": "USDC", "walletBalance": "1", "marginBalance": "1", "availableBalance": "1"}]),
    ] {
        let mut a = account_v3("30");
        a["assets"] = assets;
        let a = serde_json::to_vec(&a).unwrap();
        assert!(exchange_connectors::account::decode(&b, &a, &position_risk("BTCUSDC")).is_err());
    }
}

#[test]
fn an_idle_account_with_no_position_rows_is_flat() {
    let b = binding();
    // Both v3 endpoints list only symbols with a position or open orders, so
    // a fresh, idle account has no row for the bound symbol in either. The
    // documentation shows no empty example; `[]` is that documented case.
    let mut account = account_v3("0");
    account["positions"] = json!([]);
    let account = serde_json::to_vec(&account).unwrap();
    let o = exchange_connectors::account::decode(&b, &account, b"[]").unwrap();
    assert_eq!(
        (o.position, o.wallet, o.equivalent_cash),
        (0, 1_031_235, 1_031_235)
    );
    assert_eq!(o.equivalent_cash_tolerance, 1);
    // A flat row (open orders only) is the same flat position.
    let mut flat: Value = serde_json::from_slice(&position_risk("BTCUSDC")).unwrap();
    flat[0]["positionAmt"] = json!("0");
    let flat = serde_json::to_vec(&flat).unwrap();
    let f = exchange_connectors::account::decode(&b, &account, &flat).unwrap();
    assert_eq!((f.position, f.equivalent_cash), (0, 1_031_235));
    // A position on another symbol is still refused.
    assert!(exchange_connectors::account::decode(&b, &account, &position_risk("ETHUSDC")).is_err());
}

#[test]
fn account_v3_without_mode_fields_is_valued_from_position_risk() {
    let b = binding();
    // Account-Information-V3 has no canTrade/multiAssetsMargin/isolated.
    let mut account = account_v3("30");
    account["positions"]
        .as_array_mut()
        .unwrap()
        .push(json!({"symbol": "ETHUSDC", "positionSide": "BOTH", "positionAmt": "0"}));
    let observation = exchange_connectors::account::decode(
        &b,
        &serde_json::to_vec(&account).unwrap(),
        &position_risk("BTCUSDC"),
    )
    .unwrap();
    assert_eq!(observation.position, 30_000);
    // An open position elsewhere, or a hedge-mode row, still refuses.
    for positions in [
        json!([{"symbol": "ETHUSDC", "positionSide": "BOTH", "positionAmt": "1"}]),
        json!([{"symbol": "BTCUSDC", "positionSide": "LONG", "positionAmt": "30"}]),
    ] {
        let mut account = account_v3("30");
        account["positions"] = positions;
        let account = serde_json::to_vec(&account).unwrap();
        assert!(
            exchange_connectors::account::decode(&b, &account, &position_risk("BTCUSDC")).is_err()
        );
    }
}

#[test]
fn documented_account_and_symbol_config_are_checked_for_supported_modes() {
    let b = binding();
    let one_way = |patch: Value| {
        let mut v: Value = serde_json::from_str(fixture!("accountConfig")).unwrap();
        for (k, x) in patch.as_object().unwrap() {
            v[k] = x.clone();
        }
        serde_json::to_vec(&v).unwrap()
    };
    let symbol = |margin: &str, auto: bool| {
        let mut v: Value = serde_json::from_str(fixture!("symbolConfig")).unwrap();
        v[0]["symbol"] = json!("BTCUSDC");
        v[0]["marginType"] = json!(margin);
        v[0]["isAutoAddMargin"] = json!(auto);
        serde_json::to_vec(&v).unwrap()
    };
    let mode = |a: &[u8], s: &[u8]| exchange_connectors::account::binance_mode(&b, a, s);
    // As documented: dualSidePosition true (hedge mode) and CROSSED margin.
    assert!(
        mode(
            fixture!("accountConfig").as_bytes(),
            fixture!("symbolConfig").as_bytes()
        )
        .is_err()
    );
    let good = one_way(json!({"dualSidePosition": false}));
    assert_eq!(mode(&good, &symbol("ISOLATED", false)).unwrap().len(), 2);
    for (account, symbol) in [
        (one_way(json!({})), symbol("ISOLATED", false)),
        (
            one_way(json!({"dualSidePosition": false, "multiAssetsMargin": true})),
            symbol("ISOLATED", false),
        ),
        (
            one_way(json!({"dualSidePosition": false, "canTrade": false})),
            symbol("ISOLATED", false),
        ),
        (good.clone(), symbol("CROSSED", false)),
        (good.clone(), symbol("ISOLATED", true)),
        (good.clone(), fixture!("symbolConfig").as_bytes().to_vec()),
    ] {
        assert!(mode(&account, &symbol).is_err());
    }
}

// ----- GET /fapi/v1/income (Get-Income-History) -----

fn income() -> Vec<Value> {
    serde_json::from_str(fixture!("income")).unwrap()
}

/// The documented TRANSFER row as a USDC row of `kind`, `amount`, `symbol`.
fn income_row(kind: &str, amount: &str, symbol: &str) -> Value {
    let mut row = income()[0].clone();
    row["incomeType"] = json!(kind);
    row["info"] = json!(kind);
    row["income"] = json!(amount);
    row["asset"] = json!("USDC");
    row["symbol"] = json!(symbol);
    row
}

fn cash_facts(rows: &[Value]) -> exchange_connectors::Result<Vec<(String, i128, i128)>> {
    use mm_core::input::Fact;
    Ok(history_facts::cash(&binding(), rows)?
        .into_iter()
        .map(|f| match f {
            Fact::Cash {
                id,
                delta,
                residual,
            } => (id, delta, residual),
            _ => panic!("not a cash fact"),
        })
        .collect())
}

#[test]
fn the_documented_income_example_moves_no_usdc_wallet() {
    // As documented both rows are USDT: another asset's wallet.
    assert!(cash_facts(&income()).unwrap().is_empty());
}

#[test]
fn every_documented_income_type_is_classified() {
    use history_facts::{BINANCE_INCOME_TYPES, IncomeClass};
    assert_eq!(BINANCE_INCOME_TYPES.len(), 23);
    for (kind, class) in BINANCE_INCOME_TYPES {
        let facts = cash_facts(&[income_row(kind, "-0.37500000", "BTCUSDC")]).unwrap();
        match class {
            IncomeClass::FromTrades => assert!(facts.is_empty(), "{kind}"),
            _ => assert_eq!(
                facts,
                vec![(format!("binance:income:{kind}:9689322392"), -3750, 0)],
                "{kind}"
            ),
        }
        // Without a symbol (as the documented TRANSFER row).
        let empty = cash_facts(&[income_row(kind, "-0.37500000", "")]).unwrap();
        assert_eq!(empty.len(), usize::from(*class != IncomeClass::FromTrades));
        // Of another symbol: a wallet flow is still booked; a position's or
        // an execution's means activity elsewhere in a dedicated account.
        let other = cash_facts(&[income_row(kind, "-0.37500000", "ETHUSDC")]);
        match class {
            IncomeClass::WalletCash => assert_eq!(other.unwrap().len(), 1, "{kind}"),
            _ => assert!(other.is_err(), "{kind}"),
        }
    }
}

#[test]
fn a_first_maker_rebate_is_booked_exactly_not_refused() {
    for kind in ["COMMISSION_REBATE", "API_REBATE"] {
        // Eight decimals, finer than the 4-decimal money unit.
        let facts = cash_facts(&[income_row(kind, "0.01234567", "BTCUSDC")]).unwrap();
        assert_eq!(
            facts,
            vec![(
                format!("binance:income:{kind}:9689322392"),
                123,
                4_567 * 10i128.pow(10)
            )],
            "{kind}"
        );
    }
}

#[test]
fn an_undocumented_income_type_still_stops_recovery() {
    assert!(cash_facts(&[income_row("NEW_KIND", "1", "")]).is_err());
    // Whatever its asset.
    let mut row = income_row("NEW_KIND", "1", "");
    row["asset"] = json!("USDT");
    assert!(cash_facts(&[row]).is_err());
}

#[test]
fn income_history_is_read_for_every_symbol() {
    let pager = exchange_connectors::history::Pager::new(
        binding(),
        exchange_connectors::history::Kind::Cash,
        1,
        2,
        3,
    )
    .unwrap();
    let request = pager.request().unwrap();
    assert_eq!(request.path, "/fapi/v1/income");
    assert!(!request.parameters.contains_key("symbol"));
}
