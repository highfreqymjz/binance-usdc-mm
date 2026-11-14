//! Startup account verification of a Binance USDⓈ-M account before it may
//! carry new risk (FINAL_SYSTEM_DESIGN 1.4, 2 item 2, 15.7). Read-only: every
//! input is the body of one documented read, and the verdict is computed
//! here from those bodies alone, so it is tested on the official
//! documentation's examples without any account.
//!
//! | item | read | pass when |
//! |---|---|---|
//! | `product` | `GET /fapi/v1/exchangeInfo` (public) | the bound symbol is `contractType` `PERPETUAL`, `status` `TRADING`, `marginAsset` and `quoteAsset` `USDC` |
//! | `maker_fee_zero` | `GET /fapi/v1/commissionRate?symbol=` (signed) | `makerCommissionRate` is exactly 0 |
//! | `one_way` | `GET /fapi/v1/accountConfig` (signed) | `dualSidePosition` is false |
//! | `single_asset` | same | `multiAssetsMargin` is false |
//! | `isolated` | `GET /fapi/v1/symbolConfig?symbol=` (signed) | `marginType` is `ISOLATED` |
//! | `auto_add_margin_off` | same | `isAutoAddMargin` is false (bool, or the documented string `"false"`) |
//! | `api_key_no_withdrawal` | `GET /sapi/v1/account/apiRestrictions` (signed, `api.binance.com`; the one SAPI path the egress allowlist admits, `rest::rest_destination`) | `enableWithdrawals` and `enableInternalTransfer` false, `enableReading` true, `ipRestrict` true, and `enableFutures` true for a trading deployment, false for a read-only one |
//!
//! A read that failed or a field that is missing makes its items `Unknown`.
//! The account is eligible for new risk only when every item is `Pass`;
//! otherwise the service adds no risk. A read-only deployment only reports.
//! The owner's statement about the key (`account_check.key`) is recorded in
//! the key item's detail and is never a basis for passing it.
//!
//! Sources: <https://developers.binance.com/docs/derivatives/usds-margined-futures/market-data/rest-api/Exchange-Information>,
//! `.../account/rest-api/User-Commission-Rate`, `.../account/rest-api/Account-Config`,
//! `.../account/rest-api/Symbol-Config`,
//! <https://developers.binance.com/docs/wallet/account/api-key-permission>.
use crate::{Result, execution::Binding, hash};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The verdict of one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pass,
    Fail,
    /// The read failed or did not carry the field: not verified.
    Unknown,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub item: String,
    pub status: Status,
    /// The read it was decided from.
    pub source: String,
    pub detail: String,
    /// sha256 of the body it was decided from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_sha256: Option<String>,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Readiness {
    pub symbol: String,
    pub items: Vec<Item>,
    /// Every item passes.
    pub eligible_for_new_risk: bool,
}
/// The account owner's statement about the API key, recorded in the
/// service config. Extra information only: the key item is decided from
/// `GET /sapi/v1/account/apiRestrictions`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeyAttestation {
    /// "Enable Withdrawals" is off for this key.
    pub withdrawals_disabled: bool,
    /// The key is restricted to these IP addresses.
    pub ip_restricted_to: Vec<String>,
    /// When the owner checked it (ISO date), and who.
    pub checked: String,
}
/// The bodies of the reads (`Err` carries why a read failed).
pub struct Inputs<'a> {
    pub exchange_info: std::result::Result<&'a [u8], String>,
    pub commission: std::result::Result<&'a [u8], String>,
    pub account_config: std::result::Result<&'a [u8], String>,
    pub symbol_config: std::result::Result<&'a [u8], String>,
    pub api_restrictions: std::result::Result<&'a [u8], String>,
}

const EXCHANGE_INFO: &str = "GET /fapi/v1/exchangeInfo";
const COMMISSION: &str = "GET /fapi/v1/commissionRate";
const ACCOUNT_CONFIG: &str = "GET /fapi/v1/accountConfig";
const SYMBOL_CONFIG: &str = "GET /fapi/v1/symbolConfig";
const API_RESTRICTIONS: &str = "GET /sapi/v1/account/apiRestrictions";

fn item(name: &str, status: Status, source: &str, detail: String, raw: Option<&[u8]>) -> Item {
    Item {
        item: name.into(),
        status,
        source: source.into(),
        detail,
        evidence_sha256: raw.map(hash),
    }
}
fn parse<'a>(
    raw: &std::result::Result<&'a [u8], String>,
) -> std::result::Result<(Value, &'a [u8]), String> {
    let raw = raw.as_ref().map_err(String::clone)?;
    serde_json::from_slice(raw)
        .map(|v| (v, *raw))
        .map_err(|_| "response is not JSON".into())
}
/// `value` is the JSON boolean `false` or the string `"false"`.
fn is_false(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(b) => Some(!b),
        Value::String(s) if s == "false" => Some(true),
        Value::String(s) if s == "true" => Some(false),
        _ => None,
    }
}

/// The verdict on `inputs` for the bound symbol. `futures_trading` is
/// whether the deployment places orders: the key must then carry the
/// futures trading permission, and a read-only deployment's key must not.
pub fn evaluate(
    binding: &Binding,
    inputs: &Inputs<'_>,
    futures_trading: bool,
    attestation: Option<&KeyAttestation>,
) -> Result<Readiness> {
    binding.validate()?;
    if binding.venue != crate::Venue::Binance {
        return Err("account check is for Binance USDⓈ-M".into());
    }
    let symbol = binding.contract.identity.instrument.clone();
    let mut items = Vec::new();

    // Product.
    items.push(match parse(&inputs.exchange_info) {
        Err(e) => item("product", Status::Unknown, EXCHANGE_INFO, e, None),
        Ok((v, raw)) => {
            let row = v["symbols"]
                .as_array()
                .and_then(|rows| rows.iter().find(|r| r["symbol"].as_str() == Some(&symbol)));
            match row {
                None => item(
                    "product",
                    Status::Unknown,
                    EXCHANGE_INFO,
                    "bound symbol absent".into(),
                    Some(raw),
                ),
                Some(r) => {
                    let fields = [
                        ("contractType", "PERPETUAL"),
                        ("status", "TRADING"),
                        ("marginAsset", "USDC"),
                        ("quoteAsset", "USDC"),
                    ];
                    let missing: Vec<_> = fields
                        .iter()
                        .filter(|(k, _)| !r[*k].is_string())
                        .map(|(k, _)| *k)
                        .collect();
                    let wrong: Vec<String> = fields
                        .iter()
                        .filter(|(k, want)| r[*k].is_string() && r[*k] != *want)
                        .map(|(k, _)| format!("{k}={}", r[*k]))
                        .collect();
                    let (status, detail) = if !wrong.is_empty() {
                        (Status::Fail, wrong.join(","))
                    } else if !missing.is_empty() {
                        (Status::Unknown, format!("missing {}", missing.join(",")))
                    } else {
                        (Status::Pass, "PERPETUAL TRADING USDC/USDC".into())
                    };
                    item("product", status, EXCHANGE_INFO, detail, Some(raw))
                }
            }
        }
    });

    // Maker fee.
    items.push(match inputs.commission.as_ref() {
        Err(e) => item(
            "maker_fee_zero",
            Status::Unknown,
            COMMISSION,
            e.clone(),
            None,
        ),
        Ok(raw) => match crate::fees::binance_commission(binding, raw) {
            Ok((0, taker)) => item(
                "maker_fee_zero",
                Status::Pass,
                COMMISSION,
                format!("maker 0, taker {taker} millibp"),
                Some(raw),
            ),
            Ok((maker, taker)) => item(
                "maker_fee_zero",
                Status::Fail,
                COMMISSION,
                format!("maker {maker} millibp (must be exactly 0), taker {taker}"),
                Some(raw),
            ),
            Err(e) => item("maker_fee_zero", Status::Unknown, COMMISSION, e, Some(raw)),
        },
    });

    // Account modes.
    let account = parse(&inputs.account_config);
    for (name, field, meaning) in [
        ("one_way", "dualSidePosition", "hedge (dual-side) mode"),
        ("single_asset", "multiAssetsMargin", "multi-assets margin"),
    ] {
        items.push(match &account {
            Err(e) => item(name, Status::Unknown, ACCOUNT_CONFIG, e.clone(), None),
            Ok((v, raw)) => match is_false(&v[field]) {
                Some(true) => item(
                    name,
                    Status::Pass,
                    ACCOUNT_CONFIG,
                    format!("{field}=false"),
                    Some(raw),
                ),
                Some(false) => item(
                    name,
                    Status::Fail,
                    ACCOUNT_CONFIG,
                    format!("{meaning} on ({field}=true)"),
                    Some(raw),
                ),
                None => item(
                    name,
                    Status::Unknown,
                    ACCOUNT_CONFIG,
                    format!("{field} missing"),
                    Some(raw),
                ),
            },
        });
    }

    // Symbol modes.
    let symbol_config = parse(&inputs.symbol_config);
    let row = |v: &Value| -> Option<Value> {
        let rows = v.as_array()?;
        let mut matching = rows
            .iter()
            .filter(|r| r["symbol"].as_str() == Some(&symbol));
        let first = matching.next()?.clone();
        matching.next().is_none().then_some(first)
    };
    items.push(match &symbol_config {
        Err(e) => item("isolated", Status::Unknown, SYMBOL_CONFIG, e.clone(), None),
        Ok((v, raw)) => match row(v) {
            None => item(
                "isolated",
                Status::Unknown,
                SYMBOL_CONFIG,
                "bound symbol absent or duplicated".into(),
                Some(raw),
            ),
            Some(r) => match r["marginType"].as_str() {
                Some("ISOLATED") => item(
                    "isolated",
                    Status::Pass,
                    SYMBOL_CONFIG,
                    "marginType=ISOLATED".into(),
                    Some(raw),
                ),
                Some(other) => item(
                    "isolated",
                    Status::Fail,
                    SYMBOL_CONFIG,
                    format!("marginType={other}"),
                    Some(raw),
                ),
                None => item(
                    "isolated",
                    Status::Unknown,
                    SYMBOL_CONFIG,
                    "marginType missing".into(),
                    Some(raw),
                ),
            },
        },
    });
    items.push(match &symbol_config {
        Err(e) => item(
            "auto_add_margin_off",
            Status::Unknown,
            SYMBOL_CONFIG,
            e.clone(),
            None,
        ),
        Ok((v, raw)) => match row(v).map(|r| is_false(&r["isAutoAddMargin"])) {
            Some(Some(true)) => item(
                "auto_add_margin_off",
                Status::Pass,
                SYMBOL_CONFIG,
                "isAutoAddMargin=false".into(),
                Some(raw),
            ),
            Some(Some(false)) => item(
                "auto_add_margin_off",
                Status::Fail,
                SYMBOL_CONFIG,
                "auto-add margin on".into(),
                Some(raw),
            ),
            _ => item(
                "auto_add_margin_off",
                Status::Unknown,
                SYMBOL_CONFIG,
                "isAutoAddMargin missing".into(),
                Some(raw),
            ),
        },
    });

    // API key.
    let stated = attestation.map_or_else(
        || "; no owner statement".to_string(),
        |a| {
            format!(
                "; owner states withdrawals_disabled={}, IP {}, checked {}",
                a.withdrawals_disabled,
                a.ip_restricted_to.join(","),
                a.checked
            )
        },
    );
    items.push(match parse(&inputs.api_restrictions) {
        Err(e) => item(
            "api_key_no_withdrawal",
            Status::Unknown,
            API_RESTRICTIONS,
            format!("{e}{stated}"),
            None,
        ),
        Ok((v, raw)) => {
            let wanted = [
                ("enableWithdrawals", false),
                ("enableInternalTransfer", false),
                ("enableReading", true),
                ("ipRestrict", true),
                ("enableFutures", futures_trading),
            ];
            let mut status = Status::Pass;
            let mut fields = Vec::new();
            for (field, want) in wanted {
                let verdict = match v[field].as_bool() {
                    None => {
                        if status == Status::Pass {
                            status = Status::Unknown;
                        }
                        "missing"
                    }
                    Some(got) if got == want => "ok",
                    Some(_) => {
                        status = Status::Fail;
                        "bad"
                    }
                };
                fields.push(format!("{field}={} {verdict}", v[field]));
            }
            item(
                "api_key_no_withdrawal",
                status,
                API_RESTRICTIONS,
                format!("{}{stated}", fields.join(",")),
                Some(raw),
            )
        }
    });

    let eligible_for_new_risk = items.iter().all(|i| i.status == Status::Pass);
    Ok(Readiness {
        symbol,
        items,
        eligible_for_new_risk,
    })
}

/// The verdict in the run log: one `account_check_item` per item
/// (category `gate`; detail `<item> <status> <source>: <detail>`, value
/// `pass` 1 for Pass, else 0, `hash` the evidence sha256), then
/// one `account_check_summary` (value `eligible` 1 or 0, `failed`,
/// `unknown`).
pub fn log(runlog: &crate::runlog::RunLog, readiness: &Readiness) {
    use crate::runlog::{Category, Event, Reason};
    for i in &readiness.items {
        let status = match i.status {
            Status::Pass => "pass",
            Status::Fail => "fail",
            Status::Unknown => "unknown",
        };
        let mut event = Event::new(Category::Gate, Reason::AccountCheckItem)
            .value("pass", i128::from(i.status == Status::Pass))
            .detail(&format!("{} {status} {}: {}", i.item, i.source, i.detail));
        if let Some(h) = &i.evidence_sha256 {
            event = event.hash(h);
        }
        runlog.emit(event);
    }
    let count = |s: Status| readiness.items.iter().filter(|i| i.status == s).count() as i128;
    runlog.emit(
        Event::new(Category::Gate, Reason::AccountCheckSummary)
            .value("eligible", i128::from(readiness.eligible_for_new_risk))
            .value("failed", count(Status::Fail))
            .value("unknown", count(Status::Unknown))
            .detail(&readiness.symbol),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding() -> Binding {
        let v: Value = serde_json::from_str(include_str!(
            "../../../examples/binance-private-readonly.json"
        ))
        .unwrap();
        serde_json::from_value(v["binding"].clone()).unwrap()
    }
    fn symbol() -> String {
        binding().contract.identity.instrument
    }
    // Shapes of the official documentation's response examples, for the
    // bound symbol.
    fn exchange_info(contract_type: &str, margin: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"timezone": "UTC", "symbols": [{
            "symbol": symbol(), "pair": symbol(), "contractType": contract_type,
            "status": "TRADING", "baseAsset": "BTC", "quoteAsset": margin,
            "marginAsset": margin}]}))
        .unwrap()
    }
    fn commission(maker: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"symbol": symbol(),
            "makerCommissionRate": maker, "takerCommissionRate": "0.0004"}))
        .unwrap()
    }
    fn account_config(dual: bool, multi: bool) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({"feeTier": 0, "canTrade": true,
            "canDeposit": true, "canWithdraw": true, "dualSidePosition": dual,
            "updateTime": 0, "multiAssetsMargin": multi, "tradeGroupId": -1}))
        .unwrap()
    }
    fn symbol_config(margin: &str, auto: Value) -> Vec<u8> {
        serde_json::to_vec(
            &serde_json::json!([{"symbol": symbol(), "marginType": margin,
            "isAutoAddMargin": auto, "leverage": 21, "maxNotionalValue": "1000000"}]),
        )
        .unwrap()
    }
    // The documentation's response example with this deployment's
    // permissions: reading only, IP restricted, no withdrawals or transfers.
    fn restrictions(edit: &[(&str, Value)]) -> Vec<u8> {
        let mut v = serde_json::json!({"ipRestrict": true, "createTime": 1698645219000u64,
            "enableReading": true, "enableWithdrawals": false,
            "enableInternalTransfer": false, "enableMargin": false,
            "enableFutures": false, "permitsUniversalTransfer": false,
            "enableVanillaOptions": false, "enableFixApiTrade": false,
            "enableFixReadOnly": false, "enableSpotAndMarginTrading": false,
            "enablePortfolioMarginTrading": false});
        for (k, x) in edit {
            if x.is_null() {
                v.as_object_mut().unwrap().remove(*k);
            } else {
                v[*k] = x.clone();
            }
        }
        serde_json::to_vec(&v).unwrap()
    }
    fn key() -> KeyAttestation {
        KeyAttestation {
            withdrawals_disabled: true,
            ip_restricted_to: vec!["192.0.2.1".into()],
            checked: "2026-11-14 owner".into(),
        }
    }
    fn status(r: &Readiness, name: &str) -> Status {
        r.items.iter().find(|i| i.item == name).unwrap().status
    }

    // Every item from its documented read: a conforming account is
    // eligible; each deviation fails its own item and the account.
    #[test]
    fn a_conforming_account_is_eligible_and_each_deviation_is_refused() {
        let b = binding();
        let (info, fee, acct, sym) = (
            exchange_info("PERPETUAL", "USDC"),
            commission("0.0000"),
            account_config(false, false),
            symbol_config("ISOLATED", Value::Bool(false)),
        );
        let ok = ok_inputs(&info, &fee, &acct, &sym);
        let r = evaluate(&b, &ok, false, Some(&key())).unwrap();
        assert!(r.eligible_for_new_risk, "{r:?}");
        assert_eq!(status(&r, "api_key_no_withdrawal"), Status::Pass);
        // The documentation's string form of isAutoAddMargin.
        let sym_string = symbol_config("ISOLATED", Value::String("false".into()));
        let r = evaluate(
            &b,
            &Inputs {
                symbol_config: Ok(&sym_string),
                ..ok_inputs(&info, &fee, &acct, &sym)
            },
            false,
            Some(&key()),
        )
        .unwrap();
        assert!(r.eligible_for_new_risk);
        // The documented examples: a 2 bp maker fee, hedge mode, cross
        // margin, a quarterly contract, USDT margin.
        let cases: Vec<(&str, Vec<u8>, usize)> = vec![
            ("maker_fee_zero", commission("0.0002"), 1),
            ("one_way", account_config(true, false), 2),
            ("single_asset", account_config(false, true), 2),
            ("isolated", symbol_config("CROSSED", Value::Bool(false)), 3),
            (
                "auto_add_margin_off",
                symbol_config("ISOLATED", Value::Bool(true)),
                3,
            ),
            ("product", exchange_info("CURRENT_QUARTER", "USDC"), 0),
            ("product", exchange_info("PERPETUAL", "USDT"), 0),
        ];
        for (name, body, which) in &cases {
            let mut inputs = ok_inputs(&info, &fee, &acct, &sym);
            match which {
                0 => inputs.exchange_info = Ok(body),
                1 => inputs.commission = Ok(body),
                2 => inputs.account_config = Ok(body),
                _ => inputs.symbol_config = Ok(body),
            }
            let r = evaluate(&b, &inputs, false, Some(&key())).unwrap();
            assert_eq!(status(&r, name), Status::Fail, "{name}: {r:?}");
            assert!(!r.eligible_for_new_risk, "{name}");
        }
        // A negative maker rate (a rebate) is not zero either.
        let rebate = commission("-0.00001");
        let r = evaluate(
            &b,
            &Inputs {
                commission: Ok(&rebate),
                ..ok_inputs(&info, &fee, &acct, &sym)
            },
            false,
            Some(&key()),
        )
        .unwrap();
        assert_eq!(status(&r, "maker_fee_zero"), Status::Fail);
    }
    fn ok_inputs<'a>(info: &'a [u8], fee: &'a [u8], acct: &'a [u8], sym: &'a [u8]) -> Inputs<'a> {
        Inputs {
            exchange_info: Ok(info),
            commission: Ok(fee),
            account_config: Ok(acct),
            symbol_config: Ok(sym),
            api_restrictions: Ok(READ_ONLY_KEY.get_or_init(|| restrictions(&[]))),
        }
    }
    static READ_ONLY_KEY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();

    // The key item is decided from apiRestrictions alone: each wrong
    // permission fails it, a missing field or a failed read is unknown,
    // and the owner's statement never passes it.
    #[test]
    fn the_key_item_is_read_from_api_restrictions() {
        let b = binding();
        let (info, fee, acct, sym) = (
            exchange_info("PERPETUAL", "USDC"),
            commission("0"),
            account_config(false, false),
            symbol_config("ISOLATED", Value::Bool(false)),
        );
        let base = || ok_inputs(&info, &fee, &acct, &sym);
        let r = evaluate(&b, &base(), false, None).unwrap();
        assert!(r.eligible_for_new_risk, "{r:?}");
        let detail = &r
            .items
            .iter()
            .find(|i| i.item == "api_key_no_withdrawal")
            .unwrap();
        assert_eq!(detail.source, "GET /sapi/v1/account/apiRestrictions");
        for field in [
            "enableWithdrawals=false ok",
            "enableInternalTransfer=false ok",
            "enableReading=true ok",
            "ipRestrict=true ok",
            "enableFutures=false ok",
        ] {
            assert!(detail.detail.contains(field), "{}", detail.detail);
        }
        assert!(detail.evidence_sha256.is_some());
        // The same read-only key under a trading deployment lacks futures
        // trading; a trading key is refused for a read-only deployment.
        let r = evaluate(&b, &base(), true, None).unwrap();
        assert_eq!(status(&r, "api_key_no_withdrawal"), Status::Fail);
        let trading = restrictions(&[("enableFutures", true.into())]);
        let with = |body: &'static [u8]| Inputs {
            api_restrictions: Ok(body),
            ..base()
        };
        let trading: &'static [u8] = trading.leak();
        assert!(
            evaluate(&b, &with(trading), true, None)
                .unwrap()
                .eligible_for_new_risk
        );
        assert_eq!(
            status(
                &evaluate(&b, &with(trading), false, None).unwrap(),
                "api_key_no_withdrawal"
            ),
            Status::Fail
        );
        for (field, value) in [
            ("enableWithdrawals", Value::Bool(true)),
            ("enableInternalTransfer", Value::Bool(true)),
            ("enableReading", Value::Bool(false)),
            ("ipRestrict", Value::Bool(false)),
        ] {
            let body: &'static [u8] = restrictions(&[(field, value)]).leak();
            let r = evaluate(&b, &with(body), false, Some(&key())).unwrap();
            let i = r
                .items
                .iter()
                .find(|i| i.item == "api_key_no_withdrawal")
                .unwrap();
            assert_eq!(i.status, Status::Fail, "{field}");
            assert!(i.detail.contains(&format!("{field}=")) && i.detail.contains(" bad"));
            assert!(!r.eligible_for_new_risk);
        }
        // A missing field is unknown; a wrong one still fails beside it.
        let missing: &'static [u8] = restrictions(&[("enableWithdrawals", Value::Null)]).leak();
        let r = evaluate(&b, &with(missing), false, Some(&key())).unwrap();
        assert_eq!(status(&r, "api_key_no_withdrawal"), Status::Unknown);
        let both: &'static [u8] = restrictions(&[
            ("enableWithdrawals", Value::Null),
            ("ipRestrict", false.into()),
        ])
        .leak();
        let r = evaluate(&b, &with(both), false, None).unwrap();
        assert_eq!(status(&r, "api_key_no_withdrawal"), Status::Fail);
        // Unreachable or an error answer: unknown, whatever the owner states.
        for failed in [
            "HTTP 451".to_string(),
            "HTTP 401".into(),
            "response is not JSON".into(),
        ] {
            let r = evaluate(
                &b,
                &Inputs {
                    api_restrictions: Err(failed.clone()),
                    ..base()
                },
                false,
                Some(&key()),
            )
            .unwrap();
            let i = r
                .items
                .iter()
                .find(|i| i.item == "api_key_no_withdrawal")
                .unwrap();
            assert_eq!(i.status, Status::Unknown, "{failed}");
            assert!(i.detail.starts_with(&failed) && i.detail.contains("owner states"));
            assert!(!r.eligible_for_new_risk);
        }
        let html: &'static [u8] = b"<html>";
        assert_eq!(
            status(
                &evaluate(&b, &with(html), false, None).unwrap(),
                "api_key_no_withdrawal"
            ),
            Status::Unknown
        );
    }

    // A failed read or a missing field is not a pass: unknown, and the
    // account adds no risk.
    #[test]
    fn an_unreadable_or_incomplete_answer_is_unknown_and_not_eligible() {
        let b = binding();
        let (info, fee, acct, sym) = (
            exchange_info("PERPETUAL", "USDC"),
            commission("0"),
            account_config(false, false),
            symbol_config("ISOLATED", Value::Bool(false)),
        );
        let r = evaluate(&b, &ok_inputs(&info, &fee, &acct, &sym), false, None).unwrap();
        assert!(r.eligible_for_new_risk);
        let r = evaluate(
            &b,
            &Inputs {
                account_config: Err("HTTP 401".into()),
                ..ok_inputs(&info, &fee, &acct, &sym)
            },
            false,
            Some(&key()),
        )
        .unwrap();
        assert_eq!(status(&r, "one_way"), Status::Unknown);
        assert_eq!(status(&r, "single_asset"), Status::Unknown);
        assert!(!r.eligible_for_new_risk);
        let empty = b"{}".to_vec();
        let r = evaluate(
            &b,
            &Inputs {
                account_config: Ok(&empty),
                ..ok_inputs(&info, &fee, &acct, &sym)
            },
            false,
            Some(&key()),
        )
        .unwrap();
        assert_eq!(status(&r, "one_way"), Status::Unknown);
    }

    // The private read-only example validates, and the read-only flag
    // refuses every way to an order: execution, a control socket, the
    // decision shadow, or no private stream.
    #[test]
    fn the_private_read_only_example_validates_and_refuses_order_capability() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/binance-private-readonly.json");
        let config = crate::daemon::load(&path, 1 << 22).unwrap();
        assert!(config.read_only && config.private && config.execution.is_none());
        config.validate().unwrap();
        let demo: Value = serde_json::from_str(include_str!(
            "../../../examples/binance-demo-execution.json"
        ))
        .unwrap();
        let mut v = serde_json::to_value(&config).unwrap();
        v["execution"] = demo["execution"].clone();
        let with_execution: crate::daemon::ConfigFile = serde_json::from_value(v).unwrap();
        assert!(with_execution.validate().unwrap_err().contains("read_only"));
        for edit in [
            |v: &mut Value| v["control_socket"] = "/tmp/control".into(),
            |v: &mut Value| v["decision_shadow"] = true.into(),
            |v: &mut Value| v["private"] = false.into(),
        ] {
            let mut v = serde_json::to_value(&config).unwrap();
            edit(&mut v);
            let refused: crate::daemon::ConfigFile = serde_json::from_value(v).unwrap();
            assert!(refused.validate().is_err());
        }
    }

    // The restricted experiment example validates; core.experiment is
    // exclusive with a model release and needs a quoting execution; the
    // experiment's key must carry futures trading (`evaluate` with
    // `futures_trading`: an execution deployment).
    #[test]
    fn the_experiment_example_validates_and_is_exclusive_with_a_release() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../examples/binance-experiment.json");
        let config = crate::daemon::load(&path, 1 << 22).unwrap();
        assert!(config.core.experiment.is_some() && config.private);
        assert!(config.execution.as_ref().is_some_and(|e| !e.emergency_only));
        config.validate().unwrap();
        let mut v = serde_json::to_value(&config).unwrap();
        v["decision_shadow"] = true.into();
        let refused: crate::daemon::ConfigFile = serde_json::from_value(v).unwrap();
        assert!(refused.validate().is_err());
        let mut v = serde_json::to_value(&config).unwrap();
        v["execution"]["emergency_only"] = true.into();
        let refused: crate::daemon::ConfigFile = serde_json::from_value(v).unwrap();
        assert!(refused.validate().unwrap_err().contains("core.experiment"));
        let mut v = serde_json::to_value(&config).unwrap();
        v["model_release_file"] =
            serde_json::json!({"path": "/var/lib/mm/x/release.json", "sha256": "0".repeat(64)});
        let refused: crate::daemon::ConfigFile = serde_json::from_value(v).unwrap();
        assert!(refused.validate().unwrap_err().contains("exclusive"));
        // An execution deployment's key needs futures trading.
        let read_only_key = restrictions(&[]);
        let trading_key = restrictions(&[("enableFutures", true.into())]);
        let bind = binding();
        let (info, fee, acct, sym) = (
            exchange_info("PERPETUAL", "USDC"),
            commission("0"),
            account_config(false, false),
            symbol_config("ISOLATED", Value::Bool(false)),
        );
        let with = |key: &[u8]| {
            evaluate(
                &bind,
                &Inputs {
                    api_restrictions: Ok(key),
                    ..ok_inputs(&info, &fee, &acct, &sym)
                },
                config.execution.is_some(),
                None,
            )
            .unwrap()
        };
        assert!(with(&trading_key).eligible_for_new_risk);
        assert_eq!(
            status(&with(&read_only_key), "api_key_no_withdrawal"),
            Status::Fail
        );
    }
}
