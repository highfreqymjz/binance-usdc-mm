//! Binance registration. Socket lifecycle, encoding, admission and reconciliation
//! remain in their single shared implementations; no second wire sender exists.
use crate::{
    Result,
    adapter::{self, ExecutionAdapter, ProtocolBinding},
    execution::{self, WireRequest},
    rest::{Client, Query},
    stream::{self, Options, Record},
};
use mm_core::{contracts::Capabilities, engine::State, joint::control::Command};

#[derive(Debug, Clone, Default)]
pub struct BinanceAdapter;

impl ExecutionAdapter for BinanceAdapter {
    fn key(&self) -> &str {
        "binance"
    }
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()> {
        if options.venue.name() != self.key() {
            return Err("stream adapter venue mismatch".into());
        }
        stream::run(options, callback)
    }
    fn prepare(
        &self,
        binding: &ProtocolBinding,
        state: &State,
        command: &Command,
    ) -> Result<WireRequest> {
        adapter::validate_binding(self.key(), binding)?;
        execution::prepare(&binding.builtin()?, state, command)
    }
    fn query_request(
        &self,
        binding: &ProtocolBinding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        adapter::query_request(self.key(), binding, client, query, client_id)
    }
    fn capabilities(&self, binding: &ProtocolBinding) -> Result<Capabilities> {
        adapter::validate_binding(self.key(), binding)?;
        Ok(binding.contract.capabilities.clone())
    }
}
