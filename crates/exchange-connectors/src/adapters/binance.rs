//! Binance USDⓈ-M execution adapter.
//!
//! Implements [`crate::adapter::ExecutionAdapter`] for Binance USDⓈ-M futures.
//! All network/auth work goes through `crate::auth`, `crate::network` and
//! `crate::rest`; this module only wires the adapter contract to those
//! transports. No venue protocol logic leaks into mm-core.

use crate::{
    Environment,
    adapter::{
        AdapterContext, AdapterError, AdapterResult, Capabilities, Command, CommandReceipt,
        ConnectionInfo, ExecutionAdapter, HealthStatus, Query, QueryResponse, Subscription,
    },
    auth::Credentials,
    rest::Client,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Binance USDⓈ-M public combined stream host/path template.
pub fn binance_ws_path(symbol: &str) -> String {
    let s = symbol.to_ascii_lowercase();
    format!("/stream?streams={s}@depth@100ms/{s}@aggTrade/{s}@markPrice@1s/{s}@bookTicker")
}

/// Binance adapter. Stateless; all connection/session state is managed by the
/// caller through the transport layer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BinanceAdapter;

impl Default for BinanceAdapter {
    fn default() -> Self {
        Self
    }
}

impl ExecutionAdapter for BinanceAdapter {
    fn connect_public(&self, ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AdapterError::Transport)?;
        let path = binance_ws_path(&ctx.instrument);
        let host = match ctx.environment {
            Environment::Live => "fstream.binance.com",
            Environment::Demo => "demo-fstream.binance.com",
        };
        let _feed = crate::network::connect(host, &path, Duration::from_secs(10), 1 << 20)
            .map_err(|_| AdapterError::Transport)?;
        let connected_at_ns = u64::try_from(started.as_nanos()).unwrap_or(0);
        Ok(ConnectionInfo {
            connected_at_ns,
            endpoint: format!("wss://{host}{path}"),
            session_id: Some("binance-public".into()),
        })
    }

    fn connect_private(&self, ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AdapterError::Transport)?;
        let credentials = Credentials::from_env(ctx.venue).map_err(|_| AdapterError::Auth)?;
        let client = Client::new(ctx.venue, ctx.environment, Duration::from_secs(10), 1 << 20)
            .map_err(|_| AdapterError::InvalidConfig)?;
        let listen_key = client
            .binance_listen_key(&credentials, None)
            .map_err(|_| AdapterError::Auth)?;
        let path = format!("/private/ws/{listen_key}");
        let host = match ctx.environment {
            Environment::Live => "fstream.binance.com",
            Environment::Demo => "demo-fstream.binance.com",
        };
        let _feed = crate::network::connect(host, &path, Duration::from_secs(10), 1 << 20)
            .map_err(|_| AdapterError::Transport)?;
        let connected_at_ns = u64::try_from(started.as_nanos()).unwrap_or(0);
        Ok(ConnectionInfo {
            connected_at_ns,
            endpoint: format!("wss://{host}{path}"),
            session_id: Some("binance-private".into()),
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
        let valid = streams
            .iter()
            .all(|s| matches!(s.as_str(), "ORDER_TRADE_UPDATE" | "ACCOUNT_UPDATE"));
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

        let timestamp_ms = now_ms()?;
        let mut params = match &command.kind {
            crate::adapter::CommandKind::Place {
                side,
                price,
                quantity,
                post_only,
            } => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                p.insert(
                    "side".into(),
                    if *side == 1 {
                        "BUY".into()
                    } else {
                        "SELL".into()
                    },
                );
                p.insert("type".into(), "LIMIT".into());
                p.insert("timeInForce".into(), "GTX".into());
                p.insert(
                    "quantity".into(),
                    crate::wire_decimal(*quantity, 3).map_err(|_| AdapterError::Protocol)?,
                );
                p.insert(
                    "price".into(),
                    crate::wire_decimal(*price, 1).map_err(|_| AdapterError::Protocol)?,
                );
                if *post_only {
                    p.insert("timeInForce".into(), "GTX".into());
                }
                if let Some(client_id) = &command.client_order_id {
                    p.insert("newClientOrderId".into(), client_id.clone());
                }
                p
            }
            crate::adapter::CommandKind::Cancel { order_id } => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                if let Some(client_id) = &command.client_order_id {
                    p.insert("origClientOrderId".into(), client_id.clone());
                } else {
                    p.insert("orderId".into(), order_id.to_string());
                }
                p
            }
            crate::adapter::CommandKind::Amend {
                order_id,
                price,
                quantity,
            } => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                if let Some(client_id) = &command.client_order_id {
                    p.insert("origClientOrderId".into(), client_id.clone());
                } else {
                    p.insert("orderId".into(), order_id.to_string());
                }
                p.insert(
                    "quantity".into(),
                    crate::wire_decimal(*quantity, 3).map_err(|_| AdapterError::Protocol)?,
                );
                p.insert(
                    "price".into(),
                    crate::wire_decimal(*price, 1).map_err(|_| AdapterError::Protocol)?,
                );
                p
            }
            crate::adapter::CommandKind::Reduce { side, quantity } => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                if let Some(client_id) = &command.client_order_id {
                    p.insert("newClientOrderId".into(), client_id.clone());
                }
                p.insert(
                    "side".into(),
                    if *side == 1 {
                        "BUY".into()
                    } else {
                        "SELL".into()
                    },
                );
                p.insert("type".into(), "LIMIT".into());
                p.insert("timeInForce".into(), "IOC".into());
                p.insert("reduceOnly".into(), "true".into());
                p.insert(
                    "quantity".into(),
                    crate::wire_decimal(*quantity, 3).map_err(|_| AdapterError::Protocol)?,
                );
                p.insert(
                    "price".into(),
                    crate::wire_decimal(0, 1).map_err(|_| AdapterError::Protocol)?,
                );
                p
            }
        };

        params.insert("timestamp".into(), timestamp_ms.to_string());
        params.insert("recvWindow".into(), "5000".into());

        let _signed = binance_protocol::signed_query(&params, &credentials.secret)
            .map_err(|_| AdapterError::Auth)?;

        let (method, path) = match &command.kind {
            crate::adapter::CommandKind::Place { .. } => ("POST", "/fapi/v1/order"),
            crate::adapter::CommandKind::Cancel { .. } => ("DELETE", "/fapi/v1/order"),
            crate::adapter::CommandKind::Amend { .. } => ("PUT", "/fapi/v1/order"),
            crate::adapter::CommandKind::Reduce { .. } => ("POST", "/fapi/v1/order"),
        };

        let response = client
            .request(method, path, &params, Some(&credentials), timestamp_ms)
            .map_err(|_| AdapterError::Transport)?;

        let status = response.status;
        let accepted = (200..300).contains(&status)
            && serde_json::from_slice::<Value>(&response.body).is_ok_and(|v| {
                v.get("code").is_none() || v.get("code").and_then(Value::as_i64) == Some(200)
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

        let (method, path, mut params) = match query {
            Query::Instruments => ("GET", "/fapi/v1/exchangeInfo", BTreeMap::new()),
            Query::Book => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                p.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/depth", p)
            }
            Query::Mark => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                ("GET", "/fapi/v1/premiumIndex", p)
            }
            Query::Account => ("GET", "/fapi/v3/account", BTreeMap::new()),
            Query::Positions => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                ("GET", "/fapi/v3/positionRisk", p)
            }
            Query::OpenOrders => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                ("GET", "/fapi/v1/openOrders", p)
            }
            Query::Fills => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                p.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/userTrades", p)
            }
            Query::Order { client_order_id } => {
                let mut p = BTreeMap::new();
                p.insert("symbol".into(), ctx.instrument.clone());
                p.insert("origClientOrderId".into(), client_order_id);
                ("GET", "/fapi/v1/order", p)
            }
        };

        params.insert("timestamp".into(), timestamp_ms.to_string());
        params.insert("recvWindow".into(), "5000".into());

        let _signed = binance_protocol::signed_query(&params, &credentials.secret)
            .map_err(|_| AdapterError::Auth)?;

        let _ = _signed;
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
            message: Some("binance production wire not connected".into()),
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

    fn ctx() -> AdapterContext {
        AdapterContext {
            venue: crate::Venue::Binance,
            environment: Environment::Demo,
            instrument: "BTCUSDC".into(),
            binding: crate::execution::Binding {
                venue: crate::Venue::Binance,
                environment: Environment::Demo,
                contract: mm_core::contracts::Contract {
                    identity: mm_core::joint::controller::Identity {
                        venue: "binance".into(),
                        account: "synthetic".into(),
                        instrument: "BTCUSDC".into(),
                        settlement_currency: "USDC".into(),
                        rules_version: 1,
                        model_version: 1,
                        mandate_version: 1,
                    },
                    limits: trading_types::rules::LimitRules {
                        symbol: "BTCUSDC".into(),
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
    fn binance_adapter_is_debug_and_clone() {
        let a = BinanceAdapter;
        let _ = format!("{a:?}");
        let _b = a.clone();
    }

    #[test]
    fn binance_capabilities() {
        let adapter = BinanceAdapter;
        let caps = adapter.capabilities(&ctx()).unwrap();
        assert!(caps.post_only && caps.cancel && caps.amend && caps.reduce_only && caps.deadman);
        assert_eq!(caps.max_orders, 1000);
    }

    #[test]
    fn binance_health_defaults_unhealthy() {
        let adapter = BinanceAdapter;
        let h = adapter.health(&ctx()).unwrap();
        assert!(!h.healthy);
    }

    #[test]
    fn binance_close_ok() {
        let adapter = BinanceAdapter;
        assert!(adapter.close(&ctx()).is_ok());
    }

    #[test]
    fn binance_subscribe_private_validates_feeds() {
        let adapter = BinanceAdapter;
        assert!(
            adapter
                .subscribe_private(
                    &ctx(),
                    vec!["ORDER_TRADE_UPDATE".into(), "ACCOUNT_UPDATE".into()]
                )
                .is_ok()
        );
        assert!(
            adapter
                .subscribe_private(&ctx(), vec!["bad_feed".into()])
                .is_err()
        );
    }

    #[test]
    fn binance_subscribe_public_rejects_empty() {
        let adapter = BinanceAdapter;
        assert!(adapter.subscribe_public(&ctx(), vec![]).is_err());
    }

    #[test]
    fn binance_ws_path_lowercases_symbol() {
        let path = binance_ws_path("BTCUSDC");
        assert!(path.contains("btcusdc@depth@100ms"));
        assert!(path.contains("btcusdc@aggTrade"));
        assert!(path.contains("btcusdc@markPrice@1s"));
        assert!(path.contains("btcusdc@bookTicker"));
    }

    #[test]
    fn binance_adapter_serde() {
        let adapter = BinanceAdapter;
        let json = serde_json::to_string(&adapter).unwrap();
        let _back: BinanceAdapter = serde_json::from_str(&json).unwrap();
    }
}
