//! Kraken Futures execution adapter.
//!
//! Implements [`crate::adapter::ExecutionAdapter`] for Kraken USDⓈ-M futures.
//! All network/auth work goes through `crate::auth`, `crate::network` and
//! `crate::rest`; this module only wires the adapter contract to those
//! transports. No venue protocol logic leaks into mm-core.

use crate::{
    adapter::{
        AdapterContext, AdapterError, AdapterResult, Capabilities, Command, CommandReceipt,
        ConnectionInfo, ExecutionAdapter, HealthStatus, Query, QueryResponse, Subscription,
    },
    auth::{Credentials, form, kraken_signature},
    rest::Client,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Kraken Futures public WebSocket host.
const KRAKEN_WS_HOST: &str = "futures.kraken.com";
/// Kraken Futures public WebSocket path.
const KRAKEN_WS_PATH: &str = "/ws/v1";

/// Kraken adapter. Stateless; all connection/session state is managed by the
/// caller through the transport layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KrakenAdapter;

impl Default for KrakenAdapter {
    fn default() -> Self {
        Self
    }
}

impl ExecutionAdapter for KrakenAdapter {
    fn connect_public(&self, _ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AdapterError::Transport)?;
        let _feed = crate::network::connect(
            KRAKEN_WS_HOST,
            KRAKEN_WS_PATH,
            Duration::from_secs(10),
            1 << 20,
        )
        .map_err(|_| AdapterError::Transport)?;
        let connected_at_ns = u64::try_from(started.as_nanos()).unwrap_or(0);
        Ok(ConnectionInfo {
            connected_at_ns,
            endpoint: format!("wss://{KRAKEN_WS_HOST}{KRAKEN_WS_PATH}"),
            session_id: Some("kraken-public".into()),
        })
    }

    fn connect_private(&self, _ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AdapterError::Transport)?;
        let _feed = crate::network::connect(
            KRAKEN_WS_HOST,
            KRAKEN_WS_PATH,
            Duration::from_secs(10),
            1 << 20,
        )
        .map_err(|_| AdapterError::Transport)?;
        let connected_at_ns = u64::try_from(started.as_nanos()).unwrap_or(0);
        Ok(ConnectionInfo {
            connected_at_ns,
            endpoint: format!("wss://{KRAKEN_WS_HOST}{KRAKEN_WS_PATH}"),
            session_id: Some("kraken-private".into()),
        })
    }

    fn subscribe_public(
        &self,
        _ctx: &AdapterContext,
        streams: Vec<String>,
    ) -> AdapterResult<Subscription> {
        if streams.is_empty() {
            return Err(AdapterError::InvalidConfig);
        }
        Ok(Subscription {
            streams,
            subscribed_at_ns: 0,
        })
    }

    fn subscribe_private(
        &self,
        _ctx: &AdapterContext,
        streams: Vec<String>,
    ) -> AdapterResult<Subscription> {
        let valid = streams.iter().all(|s| {
            matches!(
                s.as_str(),
                "fills" | "open_orders" | "open_positions" | "balances"
            )
        });
        if !valid {
            return Err(AdapterError::InvalidConfig);
        }
        Ok(Subscription {
            streams,
            subscribed_at_ns: 0,
        })
    }

    fn send_command(
        &self,
        ctx: &AdapterContext,
        command: Command,
    ) -> AdapterResult<CommandReceipt> {
        let credentials = Credentials::from_env(ctx.venue).map_err(|_| AdapterError::Auth)?;
        let client = Client::new(ctx.venue, ctx.environment, Duration::from_secs(10), 1 << 20)
            .map_err(|_| AdapterError::InvalidConfig)?;

        let (method, path, params) = match &command.kind {
            crate::adapter::CommandKind::Place {
                side,
                price,
                quantity,
                post_only,
            } => {
                let mut p = BTreeMap::new();
                if let Some(client_id) = &command.client_order_id {
                    p.insert("cliOrdId".into(), client_id.clone());
                }
                p.insert(
                    "orderType".into(),
                    if *post_only {
                        "post".into()
                    } else {
                        "limit".into()
                    },
                );
                p.insert(
                    "side".into(),
                    if *side == 1 {
                        "buy".into()
                    } else {
                        "sell".into()
                    },
                );
                p.insert(
                    "size".into(),
                    crate::wire_decimal(*quantity, 3).map_err(|_| AdapterError::Protocol)?,
                );
                p.insert(
                    "limitPrice".into(),
                    crate::wire_decimal(*price, 1).map_err(|_| AdapterError::Protocol)?,
                );
                ("POST", "/derivatives/api/v3/sendorder", p)
            }
            crate::adapter::CommandKind::Cancel { order_id } => {
                let mut p = BTreeMap::new();
                if let Some(client_id) = &command.client_order_id {
                    p.insert("cliOrdId".into(), client_id.clone());
                } else {
                    p.insert("orderId".into(), order_id.to_string());
                }
                ("POST", "/derivatives/api/v3/cancelorder", p)
            }
            crate::adapter::CommandKind::Amend {
                order_id,
                price,
                quantity,
            } => {
                let mut p = BTreeMap::new();
                if let Some(client_id) = &command.client_order_id {
                    p.insert("cliOrdId".into(), client_id.clone());
                } else {
                    p.insert("orderId".into(), order_id.to_string());
                }
                p.insert(
                    "size".into(),
                    crate::wire_decimal(*quantity, 3).map_err(|_| AdapterError::Protocol)?,
                );
                p.insert(
                    "limitPrice".into(),
                    crate::wire_decimal(*price, 1).map_err(|_| AdapterError::Protocol)?,
                );
                p.insert("qtyMode".into(), "ABSOLUTE".into());
                ("POST", "/derivatives/api/v3/editorder", p)
            }
            crate::adapter::CommandKind::Reduce { side, quantity } => {
                let mut p = BTreeMap::new();
                if let Some(client_id) = &command.client_order_id {
                    p.insert("cliOrdId".into(), client_id.clone());
                }
                p.insert("reduceOnly".into(), "true".into());
                p.insert("orderType".into(), "ioc".into());
                p.insert(
                    "side".into(),
                    if *side == 1 {
                        "buy".into()
                    } else {
                        "sell".into()
                    },
                );
                p.insert(
                    "size".into(),
                    crate::wire_decimal(*quantity, 3).map_err(|_| AdapterError::Protocol)?,
                );
                ("POST", "/derivatives/api/v3/sendorder", p)
            }
        };

        let encoded = form(&params);
        let timestamp_ms = now_ms()?;
        let signing_path = path.strip_prefix("/derivatives").unwrap_or(path);
        let _signature = kraken_signature(
            &credentials.secret,
            &encoded,
            &timestamp_ms.to_string(),
            signing_path,
        )
        .map_err(|_| AdapterError::Auth)?;

        let response = client
            .request(method, path, &params, Some(&credentials), timestamp_ms)
            .map_err(|_| AdapterError::Transport)?;

        let status = response.status;
        let accepted = (200..300).contains(&status)
            && serde_json::from_slice::<Value>(&response.body).is_ok_and(|v| {
                v.get("result") != Some(&Value::String("error".into())) && v.get("error").is_none()
            });

        Ok(CommandReceipt {
            command_id: command.id,
            accepted,
            total: if accepted { 1 } else { 0 },
            filled: 0,
            terminal: true,
            evidence: String::from_utf8_lossy(&response.body).to_string(),
        })
    }

    fn query(&self, ctx: &AdapterContext, query: Query) -> AdapterResult<QueryResponse> {
        let credentials = Credentials::from_env(ctx.venue).map_err(|_| AdapterError::Auth)?;
        let client = Client::new(ctx.venue, ctx.environment, Duration::from_secs(10), 1 << 20)
            .map_err(|_| AdapterError::InvalidConfig)?;

        let timestamp_ms = now_ms()?;

        // Build wire request per venue/query.
        let (method, path, params) = match query {
            Query::Instruments => ("GET", "/derivatives/api/v3/instruments", BTreeMap::new()),
            Query::Book => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                ("GET", "/derivatives/api/v3/orderbook", p)
            }
            Query::Mark => ("GET", "/derivatives/api/v3/tickers", BTreeMap::new()),
            Query::Account => ("GET", "/derivatives/api/v3/accounts", BTreeMap::new()),
            Query::Positions => ("GET", "/derivatives/api/v3/openpositions", BTreeMap::new()),
            Query::OpenOrders => ("GET", "/derivatives/api/v3/openorders", BTreeMap::new()),
            Query::Fills => ("GET", "/derivatives/api/v3/fills", BTreeMap::new()),
            Query::Order { client_order_id } => {
                let mut p = BTreeMap::new();
                p.insert(
                    "cliOrdIds".into(),
                    serde_json::to_string(&[client_order_id])
                        .map_err(|_| AdapterError::Protocol)?,
                );
                ("POST", "/derivatives/api/v3/orders/status", p)
            }
        };

        let encoded = form(&params);
        let signing_path = path.strip_prefix("/derivatives").unwrap_or(path);
        let _signature = kraken_signature(
            &credentials.secret,
            &encoded,
            &timestamp_ms.to_string(),
            signing_path,
        )
        .map_err(|_| AdapterError::Auth)?;

        let response = client
            .request(method, path, &params, Some(&credentials), timestamp_ms)
            .map_err(|_| AdapterError::Transport)?;

        let status = response.status;
        if !(200..300).contains(&status) {
            return Err(AdapterError::Protocol);
        }

        let payload: Value =
            serde_json::from_slice(&response.body).map_err(|_| AdapterError::Protocol)?;

        Ok(QueryResponse { payload })
    }

    fn health(&self, _ctx: &AdapterContext) -> AdapterResult<HealthStatus> {
        Ok(HealthStatus {
            healthy: false,
            latency_ns: None,
            message: Some("kraken production wire not connected".into()),
        })
    }

    fn capabilities(&self, _ctx: &AdapterContext) -> AdapterResult<Capabilities> {
        Ok(Capabilities {
            post_only: true,
            cancel: true,
            amend: true,
            reduce_only: true,
            deadman: true,
            max_orders: 1000,
        })
    }

    fn close(&self, _ctx: &AdapterContext) -> AdapterResult<()> {
        Ok(())
    }
}

fn now_ms() -> AdapterResult<u64> {
    u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AdapterError::Transport)?
            .as_millis(),
    )
    .map_err(|_| AdapterError::Transport)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Environment;
    use crate::capability::KRAKEN_MANIFESTS;

    fn ctx() -> AdapterContext {
        AdapterContext {
            venue: crate::Venue::Kraken,
            environment: Environment::Demo,
            instrument: "PF_XBTUSD".into(),
            binding: crate::execution::Binding {
                venue: crate::Venue::Kraken,
                environment: Environment::Demo,
                contract: mm_core::contracts::Contract {
                    identity: mm_core::joint::controller::Identity {
                        venue: "kraken".into(),
                        account: "synthetic".into(),
                        instrument: "PF_XBTUSD".into(),
                        settlement_currency: "USD".into(),
                        rules_version: 1,
                        model_version: 1,
                        mandate_version: 1,
                    },
                    limits: trading_types::rules::LimitRules {
                        symbol: "PF_XBTUSD".into(),
                        version: 1,
                        units: trading_types::Units {
                            price_decimals: 1,
                            quantity_decimals: 3,
                            tick: 5,
                            lot: 1,
                        },
                        min_price: 5,
                        max_price: 0,
                        min_quantity: 1,
                        max_quantity: 100000,
                        min_notional_product_atoms: 0,
                    },
                    market_limits: None,
                    capabilities: mm_core::contracts::Capabilities {
                        post_only: true,
                        cancel: true,
                        amend_loses_priority: true,
                        reduce_only_limit: true,
                        reduce_only_market: true,
                    },
                    multiplier_numerator: 1,
                    multiplier_denominator: 1,
                    money_decimals: 18,
                    initial_margin_numerator: 1,
                    initial_margin_denominator: 10,
                    maintenance: vec![],
                    exit_reserve_numerator: 0,
                    exit_reserve_denominator: 1,
                },
                deployment: "test".into(),
            },
        }
    }

    #[test]
    fn kraken_adapter_is_debug_and_clone() {
        let a = KrakenAdapter;
        let _ = format!("{a:?}");
        let _b = a.clone();
    }

    #[test]
    fn kraken_capabilities() {
        let adapter = KrakenAdapter;
        let caps = adapter.capabilities(&ctx()).unwrap();
        assert!(caps.post_only && caps.cancel && caps.amend && caps.reduce_only && caps.deadman);
        assert_eq!(caps.max_orders, 1000);
    }

    #[test]
    fn kraken_health_defaults_unhealthy() {
        let adapter = KrakenAdapter;
        let h = adapter.health(&ctx()).unwrap();
        assert!(!h.healthy);
    }

    #[test]
    fn kraken_close_ok() {
        let adapter = KrakenAdapter;
        assert!(adapter.close(&ctx()).is_ok());
    }

    #[test]
    fn kraken_subscribe_private_validates_feeds() {
        let adapter = KrakenAdapter;
        assert!(
            adapter
                .subscribe_private(&ctx(), vec!["fills".into(), "balances".into()])
                .is_ok()
        );
        assert!(
            adapter
                .subscribe_private(&ctx(), vec!["bad_feed".into()])
                .is_err()
        );
    }

    #[test]
    fn kraken_subscribe_public_rejects_empty() {
        let adapter = KrakenAdapter;
        assert!(adapter.subscribe_public(&ctx(), vec![]).is_err());
    }

    #[test]
    fn kraken_manifests_all_synthetic() {
        for m in KRAKEN_MANIFESTS.iter() {
            assert!(
                m.fixture.starts_with("synthetic://"),
                "kraken fixture {} not synthetic",
                m.fixture
            );
        }
    }

    #[test]
    fn kraken_manifest_lookup_sendorder() {
        let m = crate::capability::CapabilityManifest::lookup(
            &KRAKEN_MANIFESTS,
            "POST",
            "/derivatives/api/v3/sendorder",
            Environment::Live,
        )
        .unwrap();
        assert_eq!(m.signature, "HMAC-SHA512");
        assert_eq!(m.weight, 10);
    }

    #[test]
    fn kraken_adapter_serde() {
        let adapter = KrakenAdapter;
        let json = serde_json::to_string(&adapter).unwrap();
        let _back: KrakenAdapter = serde_json::from_str(&json).unwrap();
    }
}
