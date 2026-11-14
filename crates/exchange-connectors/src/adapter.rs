//! One adapter boundary, with one implementation of each transport operation.
//!
//! Streams own their socket lifecycle inside the existing bounded worker. Order
//! preparation is pure and reuses the durable-intent encoder. The trait has no
//! naked `send` method: only execution/service handoff may authorize a write.
use crate::{
    Result,
    execution::{Binding, WireRequest},
    rest::{Client, Query},
    stream::{Options, Record},
};
use mm_core::{contracts::Capabilities, engine::State, joint::control::Command};
use std::fmt;

pub trait ExecutionAdapter: Send + Sync + fmt::Debug {
    fn key(&self) -> &str;
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()>;
    /// Pure encoding; does not grant socket, budget or risk authority.
    fn prepare(&self, binding: &Binding, state: &State, command: &Command) -> Result<WireRequest>;
    /// Pure query encoding. Caller must durably admit it before transport.
    fn query_request(
        &self,
        binding: &Binding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)>;
    fn capabilities(&self, binding: &Binding) -> Result<Capabilities>;
}

/// Shared binding guard, used before any protocol or network operation.
pub(crate) fn validate_binding(key: &str, binding: &Binding) -> Result<()> {
    binding.validate()?;
    if key != binding.venue.name() {
        return Err("adapter registry key does not match binding venue".into());
    }
    Ok(())
}

pub(crate) fn query_request(
    key: &str,
    binding: &Binding,
    client: &Client,
    query: Query,
    client_id: Option<&str>,
) -> Result<(WireRequest, bool)> {
    validate_binding(key, binding)?;
    if client.venue != binding.venue || client.environment != binding.environment {
        return Err("query transport environment mismatch".into());
    }
    client.query_wire(query, &binding.contract.identity.instrument, client_id)
}

/// Public market binding. Registry identity is independent of built-in wire
/// selectors, so a new protocol does not add variants to the economic core.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtocolBinding {
    #[serde(alias = "venue")]
    pub adapter_key: String,
    pub environment: crate::Environment,
    pub deployment: String,
    pub contract: mm_core::contracts::Contract,
}
impl ProtocolBinding {
    pub fn validate(&self) -> Result<()> {
        // 协议绑定的核心校验归 Binding（精确单位、规则、身份）；
        // 这里只承担 registry key 与合约身份的一致性。
        self.builtin()?.validate()
    }
    pub fn check_state(&self, state: &State) -> Result<()> {
        self.builtin()?.check_state(state)
    }
    pub fn client_id(&self, order_id: u64) -> Result<String> {
        self.builtin()?.client_id(order_id)
    }
    pub fn order_id(&self, client_id: &str) -> Result<u64> {
        self.builtin()?.order_id(client_id)
    }
    pub fn bind_engine(&self, engine: &mut mm_core::engine::Engine) -> Result<()> {
        self.builtin()?.bind_engine(engine)
    }
    /// Adapter implementation detail. Generic callers must select their
    /// registered protocol, never fall back to a built-in on an unknown key.
    pub fn builtin(&self) -> Result<Binding> {
        self.validate()?;
        if self.adapter_key != "binance" {
            return Err("binding requires its registered protocol implementation".into());
        }
        Ok(Binding {
            venue: crate::Venue::Binance,
            environment: self.environment,
            deployment: self.deployment.clone(),
            contract: self.contract.clone(),
        })
    }
}
impl From<&Binding> for ProtocolBinding {
    fn from(binding: &Binding) -> Self {
        Self {
            adapter_key: binding.venue.name().into(),
            environment: binding.environment,
            deployment: binding.deployment.clone(),
            contract: binding.contract.clone(),
        }
    }
}
