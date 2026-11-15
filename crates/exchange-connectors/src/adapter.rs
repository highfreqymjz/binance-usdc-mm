//! One adapter boundary, with one implementation of each transport operation.
//!
//! Streams own their socket lifecycle inside the existing bounded worker. Order
//! preparation is pure and reuses the durable-intent encoder. Transport is a
//! separate Adapter operation reached only after execution/service handoff
//! authorizes a write.
use crate::{
    Result,
    execution::{Binding, WireRequest},
    rest::{Client, Query},
    stream::{Options, Record},
};
#[cfg(feature = "live-orders")]
use crate::{auth::Credentials, rest::Response};
use mm_core::{
    contracts::Capabilities,
    engine::{Receipt, State},
    joint::control::Command,
};
use std::fmt;

/// Market/account ingress boundary. Implementations only produce transport
/// records; the daemon owns decoding, ordering, persistence and Core mutation.
pub trait InputAdapter: Send + Sync + fmt::Debug {
    fn key(&self) -> &str;
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()>;
}

/// Result of a local execution calculation. Its Core receipt is explicitly
/// typed as local evidence; feedback records return to ordinary ingress.
#[derive(Clone)]
pub struct LocalExecutionOutput {
    pub receipt: Receipt,
    pub feedback: Vec<Record>,
}

/// Core output boundary. A selected output receives only Core-produced,
/// already-admitted commands. Runtime authorization remains in the Core
/// handoff; adapters cannot mutate Core state.
pub trait OutputAdapter: Send + Sync + fmt::Debug {
    fn key(&self) -> &str;
    /// True only for an adapter explicitly implemented as a local execution
    /// target. This prevents mode selection from falling back to live send.
    fn supports_local_execution(&self) -> bool {
        false
    }
    fn prepare(&self, binding: &Binding, state: &State, command: &Command) -> Result<WireRequest>;
    fn query_request(
        &self,
        binding: &Binding,
        client: &Client,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<(WireRequest, bool)>;
    fn capabilities(&self, binding: &Binding) -> Result<Capabilities>;

    /// Execute an already-admitted command in an explicitly local target.
    /// Default implementations refuse; live venue adapters never simulate.
    fn execute_local(
        &self,
        binding: &Binding,
        state: &State,
        command: &Command,
        _request: &WireRequest,
        authorized_ns: u64,
    ) -> Result<LocalExecutionOutput> {
        let _ = (binding, state, command, authorized_ns);
        Err("output adapter does not implement local execution".into())
    }

    #[cfg(feature = "live-orders")]
    fn transmit(
        &self,
        client: &Client,
        credentials: &Credentials,
        request: &WireRequest,
        timestamp_ms: u64,
    ) -> Result<Response> {
        let _ = (client, credentials, request, timestamp_ms);
        Err("output adapter does not implement live transmission".into())
    }

    /// Route a no-send Decision Shadow result to its selected diagnostic sink.
    fn shadow_diagnostic(
        &self,
        proposal: &mm_core::joint::qvi_runtime::Proposal,
    ) -> Result<serde_json::Value> {
        Ok(serde_json::json!({
            "artifact_hash": proposal.artifact_hash,
            "engine_sequence": proposal.engine_sequence,
            "information_sequence": proposal.information_sequence,
            "account_version": proposal.account_version,
            "evaluated_ns": proposal.now_ns,
            "expires_ns": proposal.expires_ns,
            "choice": format!("{:?}", proposal.decision.choice),
            "value": proposal.decision.value,
            "continuation_value": proposal.decision.continuation_value,
            "advantage": proposal.decision.advantage,
            "epsilon_a": proposal.decision.epsilon_a,
            "residual": proposal.decision.residual,
            "candidate_plan": proposal.plan,
            "send_authorized": false,
        }))
    }
}

/// Compatibility composition for a venue adapter that supplies both halves.
pub trait ExecutionAdapter: Send + Sync + fmt::Debug {
    fn key(&self) -> &str;
    fn supports_local_execution(&self) -> bool {
        false
    }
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

    fn execute_local(
        &self,
        binding: &Binding,
        state: &State,
        command: &Command,
        request: &WireRequest,
        authorized_ns: u64,
    ) -> Result<LocalExecutionOutput> {
        let _ = (binding, state, command, request, authorized_ns);
        Err("venue adapter cannot be used as a local execution target".into())
    }

    /// Send one already-admitted request. The implementation may encode or
    /// transmit it, but cannot authorize the write or mutate Core state.
    #[cfg(feature = "live-orders")]
    fn transmit(
        &self,
        client: &Client,
        credentials: &Credentials,
        request: &WireRequest,
        timestamp_ms: u64,
    ) -> Result<Response> {
        let _ = (client, credentials, request, timestamp_ms);
        Err("adapter does not implement live transmission".into())
    }

    /// Route a no-send Decision Shadow output through the selected Adapter.
    /// Adapters may serialize or publish diagnostics, but never turn a
    /// proposal into an execution command here.
    fn shadow_diagnostic(
        &self,
        proposal: &mm_core::joint::qvi_runtime::Proposal,
    ) -> Result<serde_json::Value> {
        Ok(serde_json::json!({
            "artifact_hash": proposal.artifact_hash,
            "engine_sequence": proposal.engine_sequence,
            "information_sequence": proposal.information_sequence,
            "account_version": proposal.account_version,
            "evaluated_ns": proposal.now_ns,
            "expires_ns": proposal.expires_ns,
            "choice": format!("{:?}", proposal.decision.choice),
            "value": proposal.decision.value,
            "continuation_value": proposal.decision.continuation_value,
            "advantage": proposal.decision.advantage,
            "epsilon_a": proposal.decision.epsilon_a,
            "residual": proposal.decision.residual,
            "candidate_plan": proposal.plan,
            "send_authorized": false,
        }))
    }
}

pub(crate) struct CombinedInput(pub(crate) std::sync::Arc<dyn ExecutionAdapter>);
impl fmt::Debug for CombinedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CombinedInput").field(&self.0.key()).finish()
    }
}
impl InputAdapter for CombinedInput {
    fn key(&self) -> &str {
        self.0.key()
    }
    fn run_stream(
        &self,
        options: Options,
        callback: &mut dyn FnMut(Record) -> Result<()>,
    ) -> Result<()> {
        self.0.run_stream(options, callback)
    }
}

pub(crate) struct CombinedOutput(pub(crate) std::sync::Arc<dyn ExecutionAdapter>);
impl fmt::Debug for CombinedOutput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("CombinedOutput")
            .field(&self.0.key())
            .finish()
    }
}
impl OutputAdapter for CombinedOutput {
    fn key(&self) -> &str {
        self.0.key()
    }
    fn supports_local_execution(&self) -> bool {
        self.0.supports_local_execution()
    }
    fn prepare(&self, b: &Binding, s: &State, c: &Command) -> Result<WireRequest> {
        self.0.prepare(b, s, c)
    }
    fn query_request(
        &self,
        b: &Binding,
        c: &Client,
        q: Query,
        id: Option<&str>,
    ) -> Result<(WireRequest, bool)> {
        self.0.query_request(b, c, q, id)
    }
    fn capabilities(&self, b: &Binding) -> Result<Capabilities> {
        self.0.capabilities(b)
    }
    fn execute_local(
        &self,
        b: &Binding,
        s: &State,
        c: &Command,
        r: &WireRequest,
        t: u64,
    ) -> Result<LocalExecutionOutput> {
        self.0.execute_local(b, s, c, r, t)
    }
    #[cfg(feature = "live-orders")]
    fn transmit(&self, c: &Client, a: &Credentials, r: &WireRequest, t: u64) -> Result<Response> {
        self.0.transmit(c, a, r, t)
    }
    fn shadow_diagnostic(
        &self,
        p: &mm_core::joint::qvi_runtime::Proposal,
    ) -> Result<serde_json::Value> {
        self.0.shadow_diagnostic(p)
    }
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
