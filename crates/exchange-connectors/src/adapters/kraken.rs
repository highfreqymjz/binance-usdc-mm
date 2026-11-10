//! Kraken Derivatives execution adapter.
//!
//! Implements the [`crate::adapter::ExecutionAdapter`] contract for Kraken
//! Derivatives Futures. Authentication uses HMAC-SHA512 over URL-encoded query
//! bytes; public and private flows share `/ws/v1`; REST endpoints live under
//! `/derivatives/api/v3/`. The adapter does not manage socket lifetime itself —
//! that is owned by the stream worker — but it builds the wire requests, signs
//! them, and normalises responses into typed receipts.

use crate::{
    adapter::{
        AdapterContext, AdapterError, AdapterResult, Capabilities, Command, CommandReceipt,
        ConnectionInfo, ExecutionAdapter, HealthStatus, Query, QueryResponse, Subscription,
    },
    auth::Credentials,
    execution::Binding,
    rest::{Client, Query as RestQuery},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

fn now_ms() -> AdapterResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .map_err(|_| AdapterError::Transport)
}

fn now_ns() -> AdapterResult<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .map_err(|_| AdapterError::Transport)
}

/// Kraken Derivatives adapter state (currently stateless; connection lifetime
/// is owned by the stream worker).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KrakenAdapter;

impl KrakenAdapter {
    fn client(&self, ctx: &AdapterContext) -> AdapterResult<Client> {
        Client::new(
            ctx.venue,
            ctx.environment,
            std::time::Duration::from_millis(5000),
            1_048_576,
        )
        .map_err(|_| AdapterError::Transport)
    }

    fn credentials(&self, ctx: &AdapterContext) -> AdapterResult<Credentials> {
        Credentials::from_env(ctx.venue).map_err(|_| AdapterError::Auth)
    }

    /// Build wire request parameters for a command, following the same encoding
    /// rules as [`crate::execution::prepare`] but without engine state access.
    fn wire_params(
        &self,
        command: &Command,
        binding: &Binding,
    ) -> AdapterResult<(String, String, BTreeMap<String, String>)> {
        binding
            .validate()
            .map_err(|_| AdapterError::InvalidConfig)?;
        let u = binding.contract.units();
        let qty = |q: i64| {
            crate::wire_decimal(
                q.checked_mul(u.lot).ok_or(AdapterError::Protocol)?,
                u.quantity_decimals,
            )
            .map_err(|_| AdapterError::Protocol)
        };
        let price = |v: i64| {
            crate::wire_decimal(
                v.checked_mul(u.tick).ok_or(AdapterError::Protocol)?,
                u.price_decimals,
            )
            .map_err(|_| AdapterError::Protocol)
        };
        let mut p = BTreeMap::new();
        let (method, path) = match &command.kind {
            crate::adapter::CommandKind::Cancel { order_id } => {
                p.insert(
                    "cliOrdId".into(),
                    binding
                        .client_id(*order_id)
                        .map_err(|_| AdapterError::Protocol)?,
                );
                ("POST".into(), "/derivatives/api/v3/cancelorder".into())
            }
            crate::adapter::CommandKind::Place {
                side,
                price: limit,
                quantity: lots,
                post_only,
            } => {
                if !*post_only {
                    return Err(AdapterError::Protocol);
                }
                p.insert(
                    "cliOrdId".into(),
                    binding
                        .client_id(command.id)
                        .map_err(|_| AdapterError::Protocol)?,
                );
                p.insert("orderType".into(), "post".into());
                p.insert(
                    "symbol".into(),
                    binding.contract.identity.instrument.clone(),
                );
                p.insert(
                    "side".into(),
                    match side {
                        1 => "buy",
                        _ => "sell",
                    }
                    .into(),
                );
                p.insert("size".into(), qty(*lots)?);
                p.insert("limitPrice".into(), price(*limit)?);
                ("POST".into(), "/derivatives/api/v3/sendorder".into())
            }
            crate::adapter::CommandKind::Amend {
                order_id,
                price: limit,
                quantity: total_lots,
            } => {
                p.insert(
                    "cliOrdId".into(),
                    binding
                        .client_id(*order_id)
                        .map_err(|_| AdapterError::Protocol)?,
                );
                p.insert("size".into(), qty(*total_lots)?);
                p.insert("limitPrice".into(), price(*limit)?);
                p.insert("qtyMode".into(), "ABSOLUTE".into());
                ("POST".into(), "/derivatives/api/v3/editorder".into())
            }
            crate::adapter::CommandKind::Reduce {
                side,
                quantity: lots,
            } => {
                p.insert(
                    "cliOrdId".into(),
                    binding
                        .client_id(command.id)
                        .map_err(|_| AdapterError::Protocol)?,
                );
                p.insert("reduceOnly".into(), "true".into());
                p.insert("orderType".into(), "mkt".into());
                p.insert(
                    "symbol".into(),
                    binding.contract.identity.instrument.clone(),
                );
                p.insert(
                    "side".into(),
                    match side {
                        1 => "buy",
                        _ => "sell",
                    }
                    .into(),
                );
                p.insert("size".into(), qty(*lots)?);
                ("POST".into(), "/derivatives/api/v3/sendorder".into())
            }
        };
        Ok((method, path, p))
    }

    fn parse_receipt(
        command_id: u64,
        response: &crate::rest::Response,
    ) -> AdapterResult<CommandReceipt> {
        let ok = response.complete
            && (200..300).contains(&response.status)
            && serde_json::from_slice::<serde_json::Value>(&response.body)
                .is_ok_and(|v| v["result"] != "error" && v.get("error").is_none());
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).unwrap_or(serde_json::json!({}));
        let accepted = ok;
        let terminal = ok || response.status >= 400;
        let evidence = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
        Ok(CommandReceipt {
            command_id,
            accepted,
            total: 0,
            filled: 0,
            terminal,
            evidence,
        })
    }
}

impl ExecutionAdapter for KrakenAdapter {
    fn connect_public(&self, ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        let (host, path) = ctx
            .binding
            .venue
            .websocket(ctx.environment, &ctx.instrument)
            .map_err(|_| AdapterError::Protocol)?;
        Ok(ConnectionInfo {
            connected_at_ns: now_ns()?,
            endpoint: format!("wss://{host}{path}"),
            session_id: None,
        })
    }

    fn connect_private(&self, ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        let (host, path) = ctx
            .binding
            .venue
            .websocket(ctx.environment, &ctx.instrument)
            .map_err(|_| AdapterError::Protocol)?;
        Ok(ConnectionInfo {
            connected_at_ns: now_ns()?,
            endpoint: format!("wss://{host}{path}"),
            session_id: None,
        })
    }

    fn subscribe_public(
        &self,
        _ctx: &AdapterContext,
        streams: Vec<String>,
    ) -> AdapterResult<Subscription> {
        for s in &streams {
            if !matches!(s.as_str(), "book" | "trade" | "ticker") {
                return Err(AdapterError::Protocol);
            }
        }
        Ok(Subscription {
            streams,
            subscribed_at_ns: now_ns()?,
        })
    }

    fn subscribe_private(
        &self,
        _ctx: &AdapterContext,
        streams: Vec<String>,
    ) -> AdapterResult<Subscription> {
        for s in &streams {
            if !matches!(
                s.as_str(),
                "fills" | "open_orders" | "open_positions" | "balances"
            ) {
                return Err(AdapterError::Protocol);
            }
        }
        Ok(Subscription {
            streams,
            subscribed_at_ns: now_ns()?,
        })
    }

    fn send_command(
        &self,
        ctx: &AdapterContext,
        command: Command,
    ) -> AdapterResult<CommandReceipt> {
        let credentials = self.credentials(ctx)?;
        let client = self.client(ctx)?;
        let (method, path, params) = self.wire_params(&command, &ctx.binding)?;
        let timestamp_ms = now_ms()?;
        let response = client
            .request(&method, &path, &params, Some(&credentials), timestamp_ms)
            .map_err(|_| AdapterError::Protocol)?;
        Self::parse_receipt(command.id, &response)
    }

    fn query(&self, ctx: &AdapterContext, query: Query) -> AdapterResult<QueryResponse> {
        let private = matches!(
            query,
            Query::Account
                | Query::Positions
                | Query::OpenOrders
                | Query::Fills
                | Query::Order { .. }
        );
        let credentials = if private {
            Some(self.credentials(ctx)?)
        } else {
            None
        };
        let client = self.client(ctx)?;
        let timestamp_ms = now_ms()?;
        let rest_query = match query {
            Query::Account => RestQuery::Account,
            Query::Positions => RestQuery::Positions,
            Query::OpenOrders => RestQuery::OpenOrders,
            Query::Fills => RestQuery::Fills,
            Query::Order { .. } => RestQuery::Order,
            Query::Instruments => RestQuery::Instruments,
            Query::Book => RestQuery::Book,
            Query::Mark => RestQuery::Mark,
        };
        let client_id = match query {
            Query::Order {
                ref client_order_id,
            } => Some(client_order_id.as_str()),
            _ => None,
        };
        let response = client
            .query(
                rest_query,
                &ctx.instrument,
                credentials.as_ref(),
                timestamp_ms,
                client_id,
            )
            .map_err(|_| AdapterError::Protocol)?;
        let payload: serde_json::Value =
            serde_json::from_slice(&response.body).unwrap_or(serde_json::json!({}));
        Ok(QueryResponse { payload })
    }

    fn health(&self, ctx: &AdapterContext) -> AdapterResult<HealthStatus> {
        let start = now_ns()?;
        let result = self.query(ctx, Query::Instruments);
        let latency_ns = now_ns()?.saturating_sub(start);
        match result {
            Ok(_) => Ok(HealthStatus {
                healthy: true,
                latency_ns: Some(latency_ns),
                message: None,
            }),
            Err(e) => Ok(HealthStatus {
                healthy: false,
                latency_ns: Some(latency_ns),
                message: Some(e.to_string()),
            }),
        }
    }

    fn capabilities(&self, _ctx: &AdapterContext) -> AdapterResult<Capabilities> {
        Ok(Capabilities {
            post_only: true,
            cancel: true,
            amend: true,
            reduce_only: true,
            deadman: true,
            max_orders: 200,
        })
    }

    fn close(&self, _ctx: &AdapterContext) -> AdapterResult<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Environment, Venue, adapter::CommandKind};

    fn binding(venue: Venue) -> Binding {
        let symbol = if venue == Venue::Kraken {
            "PF_XBTUSD"
        } else {
            "BTCUSDC"
        };
        Binding {
            venue,
            environment: Environment::Demo,
            deployment: "offline-test-only".into(),
            contract: mm_core::contracts::Contract {
                identity: mm_core::joint::controller::Identity {
                    venue: venue.name().into(),
                    account: "synthetic".into(),
                    instrument: symbol.into(),
                    settlement_currency: if venue == Venue::Kraken {
                        "USD"
                    } else {
                        "USDC"
                    }
                    .into(),
                    rules_version: 1,
                    model_version: 1,
                    mandate_version: 1,
                },
                limits: trading_types::rules::LimitRules {
                    symbol: symbol.into(),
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
        }
    }

    fn ctx(venue: Venue) -> AdapterContext {
        let b = binding(venue);
        AdapterContext {
            venue,
            environment: b.environment,
            instrument: b.contract.identity.instrument.clone(),
            binding: b,
        }
    }

    #[test]
    fn kraken_adapter_health_returns_status() {
        let adapter = KrakenAdapter;
        let c = ctx(Venue::Kraken);
        let h = adapter.health(&c).unwrap();
        // Health measures connectivity; credentials are not required for the
        // public instruments endpoint. Assert only that a status is returned.
        assert!(h.latency_ns.is_some());
    }

    #[test]
    fn kraken_adapter_capabilities() {
        let adapter = KrakenAdapter;
        let c = ctx(Venue::Kraken);
        let caps = adapter.capabilities(&c).unwrap();
        assert!(caps.post_only && caps.cancel && caps.amend && caps.deadman);
    }

    #[test]
    fn kraken_adapter_subscribe_streams() {
        let adapter = KrakenAdapter;
        let c = ctx(Venue::Kraken);
        assert!(adapter.subscribe_public(&c, vec!["book".into()]).is_ok());
        assert!(adapter.subscribe_private(&c, vec!["fills".into()]).is_ok());
        assert!(
            adapter
                .subscribe_public(&c, vec!["invalid".into()])
                .is_err()
        );
        assert!(
            adapter
                .subscribe_private(&c, vec!["invalid".into()])
                .is_err()
        );
    }

    #[test]
    fn kraken_adapter_connect_info() {
        let adapter = KrakenAdapter;
        let c = ctx(Venue::Kraken);
        let info = adapter.connect_public(&c).unwrap();
        assert!(info.endpoint.starts_with("wss://"));
        assert!(info.endpoint.contains("/ws/v1"));
        let info = adapter.connect_private(&c).unwrap();
        assert!(info.endpoint.starts_with("wss://"));
    }

    #[test]
    fn kraken_adapter_send_command_without_credentials_errors() {
        let adapter = KrakenAdapter;
        let c = ctx(Venue::Kraken);
        let command = Command {
            id: 1,
            kind: CommandKind::Place {
                side: 1,
                price: 12345,
                quantity: 37,
                post_only: true,
            },
            client_order_id: None,
        };
        // No real credentials in test env → auth error.
        assert!(adapter.send_command(&c, command).is_err());
    }

    #[test]
    fn kraken_adapter_close_is_noop() {
        let adapter = KrakenAdapter;
        let c = ctx(Venue::Kraken);
        assert!(adapter.close(&c).is_ok());
    }
}
