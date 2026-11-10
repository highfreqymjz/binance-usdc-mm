//! Reserved facade for Binance. The existing budgeted execution/session path is
//! still the operational transport. This facade must not advertise a live
//! connection, subscriptions, or execution until it owns those resources and
//! consumes the same admission, precision and receipt contracts.
use crate::adapter::{
    AdapterContext, AdapterError, AdapterResult, Capabilities, Command, CommandReceipt,
    ConnectionInfo, ExecutionAdapter, HealthStatus, Query, QueryResponse, Subscription,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BinanceAdapter;

impl ExecutionAdapter for BinanceAdapter {
    fn connect_public(&self, _ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        Err(AdapterError::Unsupported)
    }
    fn connect_private(&self, _ctx: &AdapterContext) -> AdapterResult<ConnectionInfo> {
        Err(AdapterError::Unsupported)
    }
    fn subscribe_public(
        &self,
        _ctx: &AdapterContext,
        _streams: Vec<String>,
    ) -> AdapterResult<Subscription> {
        Err(AdapterError::Unsupported)
    }
    fn subscribe_private(
        &self,
        _ctx: &AdapterContext,
        _streams: Vec<String>,
    ) -> AdapterResult<Subscription> {
        Err(AdapterError::Unsupported)
    }
    fn send_command(
        &self,
        _ctx: &AdapterContext,
        _command: Command,
    ) -> AdapterResult<CommandReceipt> {
        // Never read credentials or send an unbudgeted request from this facade.
        Err(AdapterError::Unsupported)
    }
    fn query(&self, _ctx: &AdapterContext, _query: Query) -> AdapterResult<QueryResponse> {
        Err(AdapterError::Unsupported)
    }
    fn health(&self, _ctx: &AdapterContext) -> AdapterResult<HealthStatus> {
        Ok(HealthStatus {
            healthy: false,
            latency_ns: None,
            message: Some("facade transport not implemented".into()),
        })
    }
    fn capabilities(&self, _ctx: &AdapterContext) -> AdapterResult<Capabilities> {
        Ok(Capabilities::default())
    }
    fn close(&self, _ctx: &AdapterContext) -> AdapterResult<()> {
        Ok(())
    }
}
