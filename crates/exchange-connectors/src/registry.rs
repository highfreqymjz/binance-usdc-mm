//! Adapter registry: selects the venue implementation by config key.
//!
//! `default_registry()` builds in Kraken + Binance. Third adapters register
//! themselves without touching core logic. The registry contains no
//! venue-name branches for auth/endpoint/parsing/order semantics.

use crate::adapter::ExecutionAdapter;
use crate::adapters::{binance::BinanceAdapter, kraken::KrakenAdapter};
use std::collections::BTreeMap;

/// Holds all registered venue adapters, keyed by venue registry key.
#[derive(Debug, Default)]
pub struct AdapterRegistry {
    adapters: BTreeMap<String, Box<dyn ExecutionAdapter>>,
}

impl AdapterRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            adapters: BTreeMap::new(),
        }
    }

    /// Register an adapter under the given key. Returns the previous adapter
    /// if the key was already present.
    pub fn register(
        &mut self,
        key: String,
        adapter: Box<dyn ExecutionAdapter>,
    ) -> Option<Box<dyn ExecutionAdapter>> {
        self.adapters.insert(key, adapter)
    }

    /// Look up a registered adapter by key.
    pub fn get(&self, key: &str) -> Option<&dyn ExecutionAdapter> {
        self.adapters.get(key).map(|a| a.as_ref())
    }

    /// Number of registered adapters.
    pub fn len(&self) -> usize {
        self.adapters.len()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
    }

    /// Iterate registered keys.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.adapters.keys().map(|k| k.as_str())
    }
}

/// Build the default registry with Kraken and Binance built in.
///
/// This is the only place venue-specific adapter types are wired into keys.
/// Core never references venue names; it only looks up an adapter by key.
pub fn default_registry() -> AdapterRegistry {
    let mut registry = AdapterRegistry::new();
    registry.register("kraken".into(), Box::new(KrakenAdapter));
    registry.register("binance".into(), Box::new(BinanceAdapter));
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::AdapterContext;
    use crate::adapters::synthetic::{SyntheticAdapter, SyntheticConfig};
    use crate::{Environment, Venue};

    fn test_ctx() -> AdapterContext {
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
    fn registry_register_and_get() {
        let mut registry = AdapterRegistry::new();
        let adapter = Box::new(SyntheticAdapter::new(SyntheticConfig {
            healthy: true,
            ..Default::default()
        }));
        let returned = registry.register("synthetic".into(), adapter);
        assert!(returned.is_none());
        assert!(!registry.is_empty());
        assert_eq!(registry.len(), 1);
        assert!(registry.keys().any(|k| k == "synthetic"));
        let got = registry.get("synthetic").unwrap();
        let health = got.health(&test_ctx()).unwrap();
        assert!(health.healthy);
    }

    #[test]
    fn registry_default_has_kraken_and_binance() {
        let registry = default_registry();
        assert_eq!(registry.len(), 2);
        assert!(registry.get("kraken").is_some());
        assert!(registry.get("binance").is_some());
        assert!(registry.get("synthetic").is_none());
        // Health returns a status (network may or may not be available).
        let kraken_health = registry.get("kraken").unwrap().health(&test_ctx()).unwrap();
        assert!(kraken_health.latency_ns.is_some());
    }

    #[test]
    fn registry_register_overrides() {
        let mut registry = AdapterRegistry::new();
        let first = Box::new(SyntheticAdapter::default());
        let replaced = registry.register("key".into(), first);
        assert!(replaced.is_none());
        let second = Box::new(SyntheticAdapter::default());
        let replaced = registry.register("key".into(), second);
        assert!(replaced.is_some());
        assert_eq!(registry.len(), 1);
    }

    #[test]
    fn default_registry_adapters_are_cloneable() {
        let kraken = KrakenAdapter;
        let _cloned = kraken.clone();
        let binance = BinanceAdapter;
        let _cloned = binance.clone();
    }
}
