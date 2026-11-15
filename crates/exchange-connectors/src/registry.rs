//! Adapter registry: resolves the Binance implementation selected by config.
//!
//! The default production registry contains Binance only. The registry keeps
//! wire and transport details behind the connector interface; Core never
//! branches on Binance protocol names.

use crate::adapter::{
    CombinedInput, CombinedOutput, ExecutionAdapter, InputAdapter, OutputAdapter,
};
use crate::adapters::binance::BinanceAdapter;
use std::collections::BTreeMap;

/// Holds all registered venue adapters, keyed by venue registry key.
#[derive(Debug, Default)]
pub struct AdapterRegistry {
    adapters: BTreeMap<String, std::sync::Arc<dyn ExecutionAdapter>>,
    inputs: BTreeMap<String, std::sync::Arc<dyn InputAdapter>>,
    outputs: BTreeMap<String, std::sync::Arc<dyn OutputAdapter>>,
}

impl AdapterRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self {
            adapters: BTreeMap::new(),
            inputs: BTreeMap::new(),
            outputs: BTreeMap::new(),
        }
    }

    /// Register an adapter under the given key. Returns the previous adapter
    /// if the key was already present.
    pub fn register(
        &mut self,
        key: String,
        adapter: Box<dyn ExecutionAdapter>,
    ) -> Option<std::sync::Arc<dyn ExecutionAdapter>> {
        let adapter: std::sync::Arc<dyn ExecutionAdapter> = std::sync::Arc::from(adapter);
        self.inputs.insert(
            key.clone(),
            std::sync::Arc::new(CombinedInput(adapter.clone())),
        );
        self.outputs.insert(
            key.clone(),
            std::sync::Arc::new(CombinedOutput(adapter.clone())),
        );
        self.adapters.insert(key, adapter)
    }

    /// Register only a source of normalized stream records. It does not
    /// select or replace any Core command/diagnostic output route.
    pub fn register_input(
        &mut self,
        key: String,
        adapter: Box<dyn InputAdapter>,
    ) -> Option<std::sync::Arc<dyn InputAdapter>> {
        self.inputs.insert(key, std::sync::Arc::from(adapter))
    }

    /// Register only the destination for Core outputs. This can be a live
    /// venue, local calculation module, or no-send diagnostic sink.
    pub fn register_output(
        &mut self,
        key: String,
        adapter: Box<dyn OutputAdapter>,
    ) -> Option<std::sync::Arc<dyn OutputAdapter>> {
        self.outputs.insert(key, std::sync::Arc::from(adapter))
    }

    /// Look up a registered adapter by key.
    pub fn get(&self, key: &str) -> Option<&dyn ExecutionAdapter> {
        self.adapters.get(key).map(|a| a.as_ref())
    }

    pub fn input(&self, key: &str) -> Option<&dyn InputAdapter> {
        self.inputs.get(key).map(|a| a.as_ref())
    }

    pub fn output(&self, key: &str) -> crate::Result<&dyn OutputAdapter> {
        let adapter = self.outputs.get(key).ok_or("unregistered output adapter")?;
        if adapter.key() != key {
            return Err("output adapter registered under foreign key".into());
        }
        Ok(adapter.as_ref())
    }

    pub fn output_shared(&self, key: &str) -> crate::Result<std::sync::Arc<dyn OutputAdapter>> {
        let adapter = self
            .outputs
            .get(key)
            .cloned()
            .ok_or("unregistered output adapter")?;
        if adapter.key() != key {
            return Err("output adapter registered under foreign key".into());
        }
        Ok(adapter)
    }

    /// Clone the registered adapter handle into a bounded I/O worker.
    pub fn get_shared(&self, key: &str) -> Option<std::sync::Arc<dyn ExecutionAdapter>> {
        self.adapters.get(key).cloned()
    }

    /// Shared worker entry for live and fixture implementations. A configured
    /// key must resolve exactly; unknown keys never fall back to a default.
    pub fn run_stream(
        &self,
        key: &str,
        options: crate::stream::Options,
        callback: &mut dyn FnMut(crate::stream::Record) -> crate::Result<()>,
    ) -> crate::Result<()> {
        let adapter = self.input(key).ok_or("unregistered input adapter")?;
        if adapter.key() != key {
            return Err("adapter registered under foreign key".into());
        }
        adapter.run_stream(options, callback)
    }

    /// Number of registered adapters.
    pub fn len(&self) -> usize {
        self.inputs.len()
            + self
                .outputs
                .keys()
                .filter(|key| !self.inputs.contains_key(*key))
                .count()
    }

    /// Whether the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.inputs.is_empty() && self.outputs.is_empty()
    }

    /// Iterate registered keys.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.inputs
            .keys()
            .chain(
                self.outputs
                    .keys()
                    .filter(|key| !self.inputs.contains_key(*key)),
            )
            .map(|k| k.as_str())
    }
}

/// Build the default registry with Binance built in.
///
/// This is the only place venue-specific adapter types are wired into keys.
/// Core never references venue names; it only looks up an adapter by key.
pub fn default_registry() -> AdapterRegistry {
    let mut registry = AdapterRegistry::new();
    registry.register("binance".into(), Box::new(BinanceAdapter));
    registry
}
