//! Capability manifests for venue REST/WS endpoints.
//!
//! Each manifest records method, path, environment, signature scheme, units,
//! parameter inter-include rules, response/error shapes, rate weight,
//! idempotency scope, history retention, verification date, and fixture path.
//! These are unverified examples, not authority for account capabilities or
//! request-budget configuration. All fixtures are marked synthetic and never represent real
//! account data or live venue responses.

use crate::Environment;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// A single endpoint capability manifest.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CapabilityManifest {
    /// HTTP method (GET, POST, PUT, DELETE).
    pub method: String,
    /// REST path (e.g. `/derivatives/api/v3/sendorder`).
    pub path: String,
    /// Environment this manifest applies to.
    pub environment: Environment,
    /// Signature scheme (e.g. `HMAC-SHA512`, `HMAC-SHA256`).
    pub signature: String,
    /// Unit scale information (e.g. `price_decimals=1,quantity_decimals=3`).
    pub units: String,
    /// Parameters that must be included together or are mutually exclusive.
    pub parameters_interclude: Vec<String>,
    /// Documented response/error shapes.
    pub response_errors: Vec<String>,
    /// Idempotency key scope, if any.
    pub idempotent_scope: Option<String>,
    /// History retention period, if any.
    pub history_retention: Option<String>,
    /// Verification requires inspectable source/fixture evidence. Synthetic
    /// examples alone are unverified and cannot grant production capability.
    pub verified_at: Option<String>,
    /// Path to synthetic fixture (clearly marked as synthetic).
    pub fixture: String,
}

/// One explicitly identified pool. Binance IP/ORDERS dimensions must be
/// supplied separately; no single synthetic weight substitutes for both.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RequestCost {
    pub scope: String,
    pub cost: u32,
    pub source: String,
}

impl CapabilityManifest {
    /// Official Kraken request-pool cost, including request-dependent fills.
    /// Unknown or multi-dimensional budgets cannot be represented as weight=1.
    /// This evidence describes request cost, not account/product permission.
    pub fn request_cost(
        &self,
        parameters: &std::collections::BTreeMap<String, String>,
    ) -> Option<RequestCost> {
        let cost = match self.path.as_str() {
            "/derivatives/api/v3/sendorder"
            | "/derivatives/api/v3/editorder"
            | "/derivatives/api/v3/cancelorder" => 10,
            "/derivatives/api/v3/accounts"
            | "/derivatives/api/v3/openpositions"
            | "/derivatives/api/v3/openorders" => 2,
            "/derivatives/api/v3/fills" => {
                if parameters.contains_key("lastFillTime") {
                    25
                } else {
                    2
                }
            }
            "/derivatives/api/v3/orders/status" => 1,
            "/derivatives/api/v3/cancelallordersafter" => 25,
            "/derivatives/api/v3/instruments"
            | "/derivatives/api/v3/orderbook"
            | "/derivatives/api/v3/tickers" => 0,
            _ => return None,
        };
        Some(RequestCost { scope: "kraken_derivatives".into(), cost, source: "https://support.kraken.com/articles/360022635612-request-limits-rest-api-derivatives".into() })
    }

    /// Look up a manifest by method, path, and environment.
    pub fn lookup<'a>(
        manifests: &'a [CapabilityManifest],
        method: &str,
        path: &str,
        environment: Environment,
    ) -> Option<&'a CapabilityManifest> {
        manifests
            .iter()
            .find(|m| m.method == method && m.path == path && m.environment == environment)
    }
}

/// Kraken Derivatives capability manifests.
///
/// All fixture paths are synthetic (`synthetic://...`) and do not represent
/// real account data or live venue responses.
pub static KRAKEN_MANIFESTS: LazyLock<Vec<CapabilityManifest>> = LazyLock::new(|| {
    vec![
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/sendorder".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![
                "cliOrdId".into(),
                "orderType".into(),
                "side".into(),
                "size".into(),
            ],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: Some("cliOrdId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/sendorder.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/sendorder".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![
                "cliOrdId".into(),
                "orderType".into(),
                "side".into(),
                "size".into(),
            ],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: Some("cliOrdId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/sendorder.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/cancelorder".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["cliOrdId".into()],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: Some("cliOrdId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/cancelorder.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/cancelorder".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["cliOrdId".into()],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: Some("cliOrdId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/cancelorder.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/editorder".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["cliOrdId".into(), "size".into(), "limitPrice".into()],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: Some("cliOrdId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/editorder.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/editorder".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["cliOrdId".into(), "size".into(), "limitPrice".into()],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: Some("cliOrdId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/editorder.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/instruments".into(),
            environment: Environment::Live,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/instruments.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/instruments".into(),
            environment: Environment::Demo,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/instruments.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/orderbook".into(),
            environment: Environment::Live,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["result=error".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/orderbook.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/orderbook".into(),
            environment: Environment::Demo,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["result=error".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/orderbook.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/accounts".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/accounts.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/accounts".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/accounts.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/openorders".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/openorders.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/openorders".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/openorders.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/fills".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/fills.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/fills".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/fills.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/orders/status".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["cliOrdIds".into()],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/order_status.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/derivatives/api/v3/orders/status".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["cliOrdIds".into()],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/order_status.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/openpositions".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/openpositions.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/openpositions".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA512".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into(), "errorMessage".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/openpositions.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/tickers".into(),
            environment: Environment::Live,
            signature: "none".into(),
            units: "price_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/tickers.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/derivatives/api/v3/tickers".into(),
            environment: Environment::Demo,
            signature: "none".into(),
            units: "price_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["result=error".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://kraken/fixtures/tickers.json".into(),
        },
    ]
});

/// Binance USDⓈ-M capability manifests.
///
/// All fixture paths are synthetic (`synthetic://...`) and do not represent
/// real account data or live venue responses.
pub static BINANCE_MANIFESTS: LazyLock<Vec<CapabilityManifest>> = LazyLock::new(|| {
    vec![
        CapabilityManifest {
            method: "POST".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![
                "symbol".into(),
                "side".into(),
                "type".into(),
                "quantity".into(),
                "newClientOrderId".into(),
            ],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: Some("newClientOrderId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/order.json".into(),
        },
        CapabilityManifest {
            method: "POST".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![
                "symbol".into(),
                "side".into(),
                "type".into(),
                "quantity".into(),
                "newClientOrderId".into(),
            ],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: Some("newClientOrderId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/order.json".into(),
        },
        CapabilityManifest {
            method: "DELETE".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "origClientOrderId".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: Some("origClientOrderId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/cancel_order.json".into(),
        },
        CapabilityManifest {
            method: "DELETE".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "origClientOrderId".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: Some("origClientOrderId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/cancel_order.json".into(),
        },
        CapabilityManifest {
            method: "PUT".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![
                "symbol".into(),
                "origClientOrderId".into(),
                "quantity".into(),
                "price".into(),
            ],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: Some("origClientOrderId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/amend_order.json".into(),
        },
        CapabilityManifest {
            method: "PUT".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![
                "symbol".into(),
                "origClientOrderId".into(),
                "quantity".into(),
                "price".into(),
            ],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: Some("origClientOrderId".into()),
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/amend_order.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/exchangeInfo".into(),
            environment: Environment::Live,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/exchange_info.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/exchangeInfo".into(),
            environment: Environment::Demo,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/exchange_info.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/depth".into(),
            environment: Environment::Live,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "limit".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/depth.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/depth".into(),
            environment: Environment::Demo,
            signature: "none".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "limit".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/depth.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v3/account".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/account.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v3/account".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "money_decimals".into(),
            parameters_interclude: vec![],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/account.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v3/positionRisk".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/position_risk.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v3/positionRisk".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/position_risk.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/openOrders".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/open_orders.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/openOrders".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/open_orders.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/userTrades".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "limit".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/user_trades.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/userTrades".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals,money_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "limit".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/user_trades.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Live,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "origClientOrderId".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/order_query.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/order".into(),
            environment: Environment::Demo,
            signature: "HMAC-SHA256".into(),
            units: "price_decimals,quantity_decimals".into(),
            parameters_interclude: vec!["symbol".into(), "origClientOrderId".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/order_query.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/premiumIndex".into(),
            environment: Environment::Live,
            signature: "none".into(),
            units: "price_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/premium_index.json".into(),
        },
        CapabilityManifest {
            method: "GET".into(),
            path: "/fapi/v1/premiumIndex".into(),
            environment: Environment::Demo,
            signature: "none".into(),
            units: "price_decimals".into(),
            parameters_interclude: vec!["symbol".into()],
            response_errors: vec!["code".into(), "msg".into()],
            idempotent_scope: None,
            history_retention: None,
            verified_at: None,
            fixture: "synthetic://binance/fixtures/premium_index.json".into(),
        },
    ]
});

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kraken_manifest_lookup() {
        let m = CapabilityManifest::lookup(
            &KRAKEN_MANIFESTS,
            "POST",
            "/derivatives/api/v3/sendorder",
            Environment::Live,
        )
        .unwrap();
        assert_eq!(m.signature, "HMAC-SHA512");
        assert_eq!(
            m.request_cost(&std::collections::BTreeMap::new())
                .unwrap()
                .cost,
            10
        );
        assert!(m.idempotent_scope.is_some());
        assert!(m.fixture.starts_with("synthetic://"));
    }

    #[test]
    fn binance_manifest_lookup() {
        let m = CapabilityManifest::lookup(
            &BINANCE_MANIFESTS,
            "POST",
            "/fapi/v1/order",
            Environment::Demo,
        )
        .unwrap();
        assert_eq!(m.signature, "HMAC-SHA256");
        assert!(m.request_cost(&std::collections::BTreeMap::new()).is_none());
        assert!(m.fixture.starts_with("synthetic://"));
    }

    #[test]
    fn manifest_lookup_missing() {
        let m =
            CapabilityManifest::lookup(&KRAKEN_MANIFESTS, "GET", "/nonexistent", Environment::Live);
        assert!(m.is_none());
    }

    #[test]
    fn manifest_environment_mismatch() {
        let m = CapabilityManifest::lookup(
            &BINANCE_MANIFESTS,
            "POST",
            "/fapi/v1/order",
            Environment::Live,
        );
        assert!(m.is_some());
        let m = CapabilityManifest::lookup(
            &BINANCE_MANIFESTS,
            "POST",
            "/fapi/v1/order",
            Environment::Demo,
        );
        assert!(m.is_some());
    }

    #[test]
    fn all_fixtures_marked_synthetic() {
        for m in KRAKEN_MANIFESTS.iter().chain(BINANCE_MANIFESTS.iter()) {
            assert!(
                m.fixture.starts_with("synthetic://"),
                "fixture {} not marked synthetic",
                m.fixture
            );
        }
    }

    #[test]
    fn manifest_serde_roundtrip() {
        let m = CapabilityManifest::lookup(
            &KRAKEN_MANIFESTS,
            "POST",
            "/derivatives/api/v3/sendorder",
            Environment::Live,
        )
        .unwrap()
        .clone();
        let json = serde_json::to_string(&m).unwrap();
        let back: CapabilityManifest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, m);
    }
}

#[cfg(test)]
mod budget_cost_tests {
    use super::*;
    use std::collections::BTreeMap;
    #[test]
    fn fills_cost_depends_on_cursor_and_public_does_not_spend_private_pool() {
        let fills = CapabilityManifest::lookup(
            &KRAKEN_MANIFESTS,
            "GET",
            "/derivatives/api/v3/fills",
            Environment::Live,
        )
        .unwrap();
        assert_eq!(fills.request_cost(&BTreeMap::new()).unwrap().cost, 2);
        assert_eq!(
            fills
                .request_cost(&BTreeMap::from([("lastFillTime".into(), "1".into())]))
                .unwrap()
                .cost,
            25
        );
        let instruments = CapabilityManifest::lookup(
            &KRAKEN_MANIFESTS,
            "GET",
            "/derivatives/api/v3/instruments",
            Environment::Live,
        )
        .unwrap();
        assert_eq!(instruments.request_cost(&BTreeMap::new()).unwrap().cost, 0);
        assert!(
            fills.verified_at.is_none(),
            "budget documentation is not full response conformance"
        );
    }
}
