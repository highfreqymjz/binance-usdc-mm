//! Deterministic fixture stream through the same registry/worker callback as live
//! adapters. It has no credentials, sockets, fabricated ACKs or trading authority.
use crate::{
    Result,
    adapter::{ExecutionAdapter, ProtocolBinding},
    execution::WireRequest,
    rest::{Client, Query},
    stream::{Options, Record},
};
use mm_core::{contracts::Capabilities, engine::State, joint::control::Command};
use std::sync::atomic::Ordering;

#[derive(Clone, Default)]
pub struct SyntheticConfig {
    pub records: Vec<Record>,
    pub failure: Option<String>,
}
#[derive(Debug, Clone, Default)]
pub struct SyntheticAdapter {
    pub config: SyntheticConfig,
}
impl SyntheticAdapter {
    pub fn new(config: SyntheticConfig) -> Self {
        Self { config }
    }
}
impl ExecutionAdapter for SyntheticAdapter {
    fn key(&self) -> &str {
        "synthetic"
    }
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()> {
        for record in &self.config.records {
            if options.stop.load(Ordering::Relaxed)
                || options
                    .duration
                    .is_some_and(|d| options.origin.elapsed() >= d)
            {
                return Ok(());
            }
            // Fixture identity must agree with the consuming market context.
            if record.venue != options.venue
                || record.environment != options.environment
                || record.symbol != options.symbol
            {
                return Err("synthetic stream identity mismatch".into());
            }
            callback(record.clone())?;
        }
        match &self.config.failure {
            Some(reason) => Err(reason.clone()),
            None => Ok(()),
        }
    }
    fn prepare(
        &self,
        _binding: &ProtocolBinding,
        _state: &State,
        _command: &Command,
    ) -> Result<WireRequest> {
        Err("fixture stream has no venue mutation capability".into())
    }
    fn query_request(
        &self,
        _binding: &ProtocolBinding,
        _client: &Client,
        _query: Query,
        _client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        Err("fixture stream has no network query capability".into())
    }
    fn capabilities(&self, _binding: &ProtocolBinding) -> Result<Capabilities> {
        Ok(Capabilities {
            post_only: false,
            cancel: false,
            amend_loses_priority: false,
            reduce_only_limit: false,
            reduce_only_market: false,
        })
    }
}

impl std::fmt::Debug for SyntheticConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Raw records can contain account evidence; diagnostics disclose counts only.
        f.debug_struct("SyntheticConfig")
            .field("records", &self.records.len())
            .field("failed", &self.failure.is_some())
            .finish()
    }
}
