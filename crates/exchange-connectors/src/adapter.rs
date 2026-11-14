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
