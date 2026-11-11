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
    fn prepare(
        &self,
        binding: &ProtocolBinding,
        state: &State,
        command: &Command,
    ) -> Result<WireRequest>;
    /// Pure query encoding. Caller must durably admit it before transport.
    fn query_request(
        &self,
        binding: &ProtocolBinding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)>;
    fn capabilities(&self, binding: &ProtocolBinding) -> Result<Capabilities>;
}

/// Shared binding guard, used before any protocol or network operation.
pub(crate) fn validate_binding(key: &str, binding: &ProtocolBinding) -> Result<()> {
    binding.validate()?;
    if key != binding.adapter_key {
        return Err("adapter registry key does not match binding venue".into());
    }
    Ok(())
}

pub(crate) fn query_request(
    key: &str,
    binding: &ProtocolBinding,
    client: &Client,
    query: Query,
    client_id: Option<&str>,
) -> Result<(WireRequest, bool)> {
    validate_binding(key, binding)?;
    if client.venue.name() != binding.adapter_key || client.environment != binding.environment {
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
        self.contract.validate()?;
        if self.adapter_key.is_empty()
            || self.deployment.is_empty()
            || self.adapter_key != self.contract.identity.venue
            || !self
                .adapter_key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err("incomplete protocol binding".into());
        }
        Ok(())
    }
    pub fn check_state(&self, state: &State) -> Result<()> {
        self.validate()?;
        if mm_core::joint::controller::fingerprint(&self.contract)?
            != mm_core::joint::controller::fingerprint(&state.config.contract)?
        {
            return Err("protocol/core contract mismatch".into());
        }
        Ok(())
    }
    pub fn client_id(&self, order_id: u64) -> Result<String> {
        self.validate()?;
        let namespace = crate::hash(
            serde_json::to_string(&(
                &self.adapter_key,
                self.environment,
                &self.contract.identity.account,
                &self.contract.identity.instrument,
                &self.deployment,
            ))
            .map_err(|e| e.to_string())?
            .as_bytes(),
        );
        Ok(format!("mm{}{:016x}", &namespace[..16], order_id))
    }
    pub fn order_id(&self, client_id: &str) -> Result<u64> {
        if client_id.len() != 34 || !client_id.is_ascii() {
            return Err("foreign client order id".into());
        }
        let id =
            u64::from_str_radix(&client_id[18..], 16).map_err(|_| "invalid client order id")?;
        if self.client_id(id)? != client_id {
            return Err("foreign client order namespace".into());
        }
        Ok(id)
    }
    pub fn bind_engine(&self, engine: &mut mm_core::engine::Engine) -> Result<()> {
        self.check_state(engine.state())?;
        let fingerprint = mm_core::joint::controller::fingerprint(&(
            &self.adapter_key,
            self.environment,
            &self.deployment,
            &self.contract.identity.account,
            &self.contract.identity.instrument,
        ))?;
        if engine.state().adapter_binding.as_ref() != Some(&fingerprint) {
            engine.apply(mm_core::engine::Event::BindAdapter { fingerprint })?;
        }
        Ok(())
    }
    /// Adapter implementation detail. Generic callers must select their
    /// registered protocol, never fall back to a built-in on an unknown key.
    pub fn builtin(&self) -> Result<Binding> {
        self.validate()?;
        let venue = match self.adapter_key.as_str() {
            "kraken" => crate::Venue::Kraken,
            "binance" => crate::Venue::Binance,
            _ => return Err("binding requires its registered protocol implementation".into()),
        };
        Ok(Binding {
            venue,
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
