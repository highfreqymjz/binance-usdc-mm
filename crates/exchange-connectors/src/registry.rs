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

    /// Shared worker entry for live and fixture implementations. A configured
    /// key must resolve exactly; unknown keys never fall back to another venue.
    pub fn run_stream(
        &self,
        key: &str,
        options: crate::stream::Options,
        callback: &mut dyn FnMut(crate::stream::Record) -> crate::Result<()>,
    ) -> crate::Result<()> {
        let adapter = self.get(key).ok_or("unregistered adapter")?;
        if adapter.key() != key {
            return Err("adapter registered under foreign key".into());
        }
        adapter.run_stream(options, callback)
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
