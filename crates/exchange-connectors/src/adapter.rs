//! Execution adapter contract: venue-neutral connection, subscription,
//! command, query, capability and health interface.
//!
//! The shared core (mm-core) never imports venue protocol, auth or endpoint
//! code. All venue-specific concerns (authentication, endpoints, book parsing,
//! order semantics) live behind this trait. A third adapter can be added by
//! implementing this trait and registering it in [`crate::registry::AdapterRegistry`]
//! without touching core logic.

use crate::execution::Binding;
use crate::{Environment, Venue};
use serde::{Deserialize, Serialize};
use std::fmt;

/// Context passed to every adapter call. Identifies the venue, environment,
/// instrument and binding used for this adapter instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdapterContext {
    pub venue: Venue,
    pub environment: Environment,
    pub instrument: String,
    pub binding: Binding,
}

/// Typed adapter errors. Core recovery/retry decisions depend on the variant,
/// not on error text, so no venue-specific error strings leak into the core.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum AdapterError {
    Protocol,
    Auth,
    RateLimited,
    Unknown,
    Unsupported,
    InvalidConfig,
    Transport,
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Protocol => write!(f, "protocol error"),
            Self::Auth => write!(f, "authentication or authorization error"),
            Self::RateLimited => write!(f, "rate limited"),
            Self::Unknown => write!(f, "unknown result"),
            Self::Unsupported => write!(f, "unsupported operation"),
            Self::InvalidConfig => write!(f, "invalid configuration"),
            Self::Transport => write!(f, "transport error"),
        }
    }
}

impl std::error::Error for AdapterError {}

impl From<AdapterError> for String {
    fn from(e: AdapterError) -> Self {
        e.to_string()
    }
}

/// Adapter capabilities, advertised per venue/account/product. Unknown
/// capabilities default to unavailable; nothing is silently upgraded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct Capabilities {
    pub post_only: bool,
    pub cancel: bool,
    pub amend: bool,
    pub reduce_only: bool,
    pub deadman: bool,
    pub max_orders: usize,
}

/// Result of connecting to a public or private endpoint.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ConnectionInfo {
    pub connected_at_ns: u64,
    pub endpoint: String,
    pub session_id: Option<String>,
}

/// Result of subscribing to one or more streams.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Subscription {
    pub streams: Vec<String>,
    pub subscribed_at_ns: u64,
}

/// Kind of command submitted to the venue by the adapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum CommandKind {
    Place {
        side: i8,
        price: i64,
        quantity: i64,
        post_only: bool,
    },
    Cancel {
        order_id: u64,
    },
    Amend {
        order_id: u64,
        price: i64,
        quantity: i64,
    },
    Reduce {
        side: i8,
        quantity: i64,
    },
}

/// Command submitted to the venue by the adapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Command {
    pub id: u64,
    pub kind: CommandKind,
    pub client_order_id: Option<String>,
}

/// Receipt returned after a command is sent to the venue.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CommandReceipt {
    pub command_id: u64,
    pub accepted: bool,
    pub total: i64,
    pub filled: i64,
    pub terminal: bool,
    pub evidence: String,
}

/// Query issued to the venue (market data or account data).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Query {
    Account,
    Positions,
    OpenOrders,
    Fills,
    Order { client_order_id: String },
    Instruments,
    Book,
    Mark,
}

/// Response to a query. The payload is raw venue JSON normalised by the
/// adapter; the core never interprets venue wire shapes.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct QueryResponse {
    pub payload: serde_json::Value,
}

/// Health status of a venue connection.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HealthStatus {
    pub healthy: bool,
    pub latency_ns: Option<u64>,
    pub message: Option<String>,
}

/// Alias for adapter method results. Core decisions depend on the typed error
/// variant, never on error text.
pub type AdapterResult<T> = std::result::Result<T, AdapterError>;

/// Venue-neutral execution adapter contract.
///
/// All methods take `&self`; stateful adapters use interior mutability. Every
/// method returns a typed `AdapterResult` so core decisions never depend on
/// error text. Implementations are `Send + Sync + Debug` so they can live
/// behind the registry and be shared across reactor threads.
pub trait ExecutionAdapter: Send + Sync + fmt::Debug {
    /// Open the public (market-data) connection for this context.
    fn connect_public(&self, ctx: &AdapterContext) -> AdapterResult<ConnectionInfo>;

    /// Open the private (account/trading) connection for this context.
    fn connect_private(&self, ctx: &AdapterContext) -> AdapterResult<ConnectionInfo>;

    /// Subscribe to public streams (e.g. book, ticker, trades).
    fn subscribe_public(
        &self,
        ctx: &AdapterContext,
        streams: Vec<String>,
    ) -> AdapterResult<Subscription>;

    /// Subscribe to private streams (e.g. fills, orders, account).
    fn subscribe_private(
        &self,
        ctx: &AdapterContext,
        streams: Vec<String>,
    ) -> AdapterResult<Subscription>;

    /// Send a prepared command to the venue. Returns a typed receipt; the core
    /// decides whether the outcome is accepted, unknown or rejected.
    fn send_command(&self, ctx: &AdapterContext, command: Command)
    -> AdapterResult<CommandReceipt>;

    /// Query market or account data. Returns raw venue JSON in the payload.
    fn query(&self, ctx: &AdapterContext, query: Query) -> AdapterResult<QueryResponse>;

    /// Report connection health.
    fn health(&self, ctx: &AdapterContext) -> AdapterResult<HealthStatus>;

    /// Advertise venue capabilities for this context.
    fn capabilities(&self, ctx: &AdapterContext) -> AdapterResult<Capabilities>;

    /// Close the connection(s) for this context.
    fn close(&self, ctx: &AdapterContext) -> AdapterResult<()>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_error_display_and_serde() {
        let e = AdapterError::Auth;
        assert_eq!(e.to_string(), "authentication or authorization error");
        let json = serde_json::to_string(&AdapterError::RateLimited).unwrap();
        let back: AdapterError = serde_json::from_str(&json).unwrap();
        assert_eq!(back, AdapterError::RateLimited);
    }

    #[test]
    fn capabilities_default_and_serde() {
        let caps = Capabilities::default();
        assert!(!caps.post_only);
        let json = serde_json::to_string(&caps).unwrap();
        let back: Capabilities = serde_json::from_str(&json).unwrap();
        assert_eq!(back, caps);
    }

    #[test]
    fn connection_info_roundtrip() {
        let info = ConnectionInfo {
            connected_at_ns: 1_000_000,
            endpoint: "wss://example.com".into(),
            session_id: Some("sess-1".into()),
        };
        let json = serde_json::to_string(&info).unwrap();
        let back: ConnectionInfo = serde_json::from_str(&json).unwrap();
        assert_eq!(back, info);
    }

    #[test]
    fn command_kind_ser_de() {
        let kind = CommandKind::Place {
            side: 1,
            price: 5000,
            quantity: 1,
            post_only: true,
        };
        let json = serde_json::to_string(&kind).unwrap();
        let back: CommandKind = serde_json::from_str(&json).unwrap();
        assert_eq!(back, kind);
    }

    #[test]
    fn query_kind_serde() {
        let q = Query::Order {
            client_order_id: "mmabc123".into(),
        };
        let json = serde_json::to_string(&q).unwrap();
        let back: Query = serde_json::from_str(&json).unwrap();
        assert_eq!(back, q);
    }

    #[test]
    fn health_status_roundtrip() {
        let h = HealthStatus {
            healthy: true,
            latency_ns: Some(500),
            message: None,
        };
        let json = serde_json::to_string(&h).unwrap();
        let back: HealthStatus = serde_json::from_str(&json).unwrap();
        assert_eq!(back, h);
    }
}
