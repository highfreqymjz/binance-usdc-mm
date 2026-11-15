//! Binance registration. Socket lifecycle, encoding, admission and reconciliation
//! remain in their single shared implementations; no second wire sender exists.
#[cfg(feature = "live-orders")]
use crate::rest::Response;
use crate::{
    Result,
    adapter::{self, ExecutionAdapter},
    execution::{self, Binding, WireRequest},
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
    fn prepare(&self, binding: &Binding, state: &State, command: &Command) -> Result<WireRequest> {
        adapter::validate_binding(self.key(), binding)?;
        execution::prepare(binding, state, command)
    }
    fn query_request(
        &self,
        binding: &Binding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        adapter::query_request(self.key(), binding, client, query, client_id)
    }
    fn capabilities(&self, binding: &Binding) -> Result<Capabilities> {
        adapter::validate_binding(self.key(), binding)?;
        Ok(Capabilities {
            post_only: true,
            cancel: true,
            amend_loses_priority: true,
            reduce_only_limit: true,
            reduce_only_market: true,
        })
    }

    #[cfg(feature = "live-orders")]
    fn transmit(
        &self,
        client: &Client,
        credentials: &crate::auth::Credentials,
        request: &WireRequest,
        timestamp_ms: u64,
    ) -> Result<Response> {
        client.request(
            &request.method,
            &request.path,
            &request.parameters,
            Some(credentials),
            timestamp_ms,
        )
    }
}
