//! Synthetic (mock) exchange adapter.
//!
//! A deterministic third adapter used for conformance and fault-injection
//! tests. It exercises the [`crate::registry::AdapterRegistry`] without
//! touching any real venue protocol, proving that a third adapter can be added
//! without modifying core or Kraken/Binance code.
//!
//! Behaviour is fully configurable through [`SyntheticConfig`]:
//! - `accept_commands` — whether `send_command` accepts or rejects commands.
//! - `accept_command_ids` — if `accept_commands` is `None`, only the listed
//!   command ids are accepted; all others are rejected.
//! - `reject_command_ids` — command ids that are always rejected regardless of
//!   the allow-list.
//! - `query_payloads` — canned responses keyed by query kind name.
//! - `healthy` — whether `health` reports healthy.
//! - `fail_connect` — whether connect calls fail.
//! - `auth_required` — whether connect_private requires credentials.

use crate::adapter::{
    AdapterContext, AdapterError, AdapterResult, Capabilities, Command, CommandReceipt,
    ConnectionInfo, ExecutionAdapter, HealthStatus, Query, QueryResponse, Subscription,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Configuration driving synthetic adapter behaviour. All fields are
/// deterministic so conformance tests can assert exact outcomes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SyntheticConfig {
    /// If `Some`, every `send_command` returns accepted when `true` and
    /// rejected when `false`. When `None`, per-command id rules apply.
    pub accept_commands: Option<bool>,
    /// Command ids accepted when `accept_commands` is `None`.
    pub accept_command_ids: Vec<u64>,
    /// Command ids always rejected, overriding the allow-list.
    pub reject_command_ids: Vec<u64>,
    /// Canned query payloads keyed by query kind name. Queries with no canned
    /// payload return an empty object.
    pub query_payloads: BTreeMap<String, serde_json::Value>,
    /// Whether `health` reports healthy.
    pub healthy: bool,
    /// Whether connect calls fail with `AdapterError::Transport`.
    pub fail_connect: bool,
    /// Whether `connect_private` requires non-empty client order id / key
    /// material in the context binding.
    pub auth_required: bool,
    /// Latency reported by `health`, in nanoseconds.
    pub latency_ns: Option<u64>,
}

/// Deterministic synthetic adapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct SyntheticAdapter {
    pub config: SyntheticConfig,
}

impl SyntheticAdapter {
    pub fn new(config: SyntheticConfig) -> Self {
        Self { config }
    }

    fn accept_command(&self, id: u64) -> bool {
        match self.config.accept_commands {
            Some(accept) => accept,
            None => {
                if self.config.reject_command_ids.contains(&id) {
                    return false;
                }
                self.config.accept_command_ids.contains(&id)
            }
        }
    }
}

impl ExecutionAdapter for SyntheticAdapter {
    fn connect_public(&self, _ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        if self.config.fail_connect {
            return Err(AdapterError::Transport);
        }
        Ok(ConnectionInfo {
            connected_at_ns: 0,
            endpoint: "synthetic://public".into(),
            session_id: Some("synthetic-public".into()),
        })
    }

    fn connect_private(&self, ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        if self.config.fail_connect {
            return Err(AdapterError::Transport);
        }
        if self.config.auth_required && ctx.binding.deployment.is_empty() {
            return Err(AdapterError::Auth);
        }
        Ok(ConnectionInfo {
            connected_at_ns: 0,
            endpoint: "synthetic://private".into(),
            session_id: Some("synthetic-private".into()),
        })
    }

    fn subscribe_public(
        &self,
        _ctx: &AdapterContext,
        streams: Vec<String>,
    ) -> AdapterResult<Subscription> {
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
        Ok(Subscription {
            streams,
            subscribed_at_ns: 0,
        })
    }

    fn send_command(
        &self,
        _ctx: &AdapterContext,
        command: Command,
    ) -> AdapterResult<CommandReceipt> {
        let accepted = self.accept_command(command.id);
        Ok(CommandReceipt {
            command_id: command.id,
            accepted,
            total: if accepted { 1 } else { 0 },
            filled: 0,
            terminal: true,
            evidence: if accepted {
                "synthetic-accepted".into()
            } else {
                "synthetic-rejected".into()
            },
        })
    }

    fn query(&self, _ctx: &AdapterContext, query: Query) -> AdapterResult<QueryResponse> {
        let kind = match &query {
            Query::Account => "account",
            Query::Positions => "positions",
            Query::OpenOrders => "open_orders",
            Query::Fills => "fills",
            Query::Order { .. } => "order",
            Query::Instruments => "instruments",
            Query::Book => "book",
            Query::Mark => "mark",
        };
        let payload = self
            .config
            .query_payloads
            .get(kind)
            .cloned()
            .unwrap_or_else(|| serde_json::json!({}));
        Ok(QueryResponse { payload })
    }

    fn health(&self, _ctx: &AdapterContext) -> AdapterResult<HealthStatus> {
        Ok(HealthStatus {
            healthy: self.config.healthy,
            latency_ns: self.config.latency_ns,
            message: if self.config.healthy {
                None
            } else {
                Some("synthetic unhealthy".into())
            },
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AdapterContext, AdapterError, Command, CommandKind, Environment, ExecutionAdapter, Query,
        Venue,
    };
    use trading_types::Units;

    fn ctx() -> AdapterContext {
        AdapterContext {
            venue: Venue::Kraken,
            environment: Environment::Demo,
            instrument: "PF_XBTUSD".into(),
            binding: crate::execution::Binding {
                venue: Venue::Kraken,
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
                        units: Units {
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

    fn command(id: u64) -> Command {
        Command {
            id,
            kind: CommandKind::Place {
                side: 1,
                price: 5000,
                quantity: 1,
                post_only: true,
            },
            client_order_id: None,
        }
    }

    #[test]
    fn synthetic_accept_all_and_reject_all() {
        let accept_all = SyntheticAdapter::new(SyntheticConfig {
            accept_commands: Some(true),
            ..Default::default()
        });
        let r = accept_all.send_command(&ctx(), command(1)).unwrap();
        assert!(r.accepted);
        assert_eq!(r.evidence, "synthetic-accepted");

        let reject_all = SyntheticAdapter::new(SyntheticConfig {
            accept_commands: Some(false),
            ..Default::default()
        });
        let r = reject_all.send_command(&ctx(), command(1)).unwrap();
        assert!(!r.accepted);
        assert_eq!(r.evidence, "synthetic-rejected");
    }

    #[test]
    fn synthetic_allow_list_and_deny_list() {
        let adapter = SyntheticAdapter::new(SyntheticConfig {
            accept_commands: None,
            accept_command_ids: vec![1, 2],
            reject_command_ids: vec![2],
            ..Default::default()
        });
        assert!(adapter.send_command(&ctx(), command(1)).unwrap().accepted);
        assert!(!adapter.send_command(&ctx(), command(2)).unwrap().accepted); // denied overrides
        assert!(!adapter.send_command(&ctx(), command(3)).unwrap().accepted); // not on allow list
    }

    #[test]
    fn synthetic_canned_query() {
        let mut payloads = BTreeMap::new();
        payloads.insert("account".into(), serde_json::json!({"balance": 100}));
        let adapter = SyntheticAdapter::new(SyntheticConfig {
            query_payloads: payloads,
            ..Default::default()
        });
        let acc = adapter.query(&ctx(), Query::Account).unwrap().payload;
        assert_eq!(acc["balance"], 100);
        let empty = adapter.query(&ctx(), Query::Book).unwrap().payload;
        assert_eq!(empty, serde_json::json!({}));
    }

    #[test]
    fn synthetic_health_and_capabilities() {
        let adapter = SyntheticAdapter::new(SyntheticConfig {
            healthy: true,
            latency_ns: Some(123),
            ..Default::default()
        });
        let h = adapter.health(&ctx()).unwrap();
        assert!(h.healthy);
        assert_eq!(h.latency_ns, Some(123));

        let caps = adapter.capabilities(&ctx()).unwrap();
        assert!(caps.post_only && caps.cancel && caps.deadman);
        assert_eq!(caps.max_orders, 1000);
    }

    #[test]
    fn synthetic_connect_fails_and_auth() {
        let failing = SyntheticAdapter::new(SyntheticConfig {
            fail_connect: true,
            ..Default::default()
        });
        assert!(matches!(
            failing.connect_public(&ctx()).unwrap_err(),
            AdapterError::Transport
        ));

        let authed = SyntheticAdapter::new(SyntheticConfig {
            auth_required: true,
            ..Default::default()
        });
        let mut no_deploy_ctx = ctx();
        no_deploy_ctx.binding.deployment = String::new();
        assert!(matches!(
            authed.connect_private(&no_deploy_ctx).unwrap_err(),
            AdapterError::Auth
        ));
    }

    #[test]
    fn synthetic_serde_roundtrip() {
        let adapter = SyntheticAdapter::default();
        let json = serde_json::to_string(&adapter).unwrap();
        let back: SyntheticAdapter = serde_json::from_str(&json).unwrap();
        assert_eq!(back, adapter);
    }
}
