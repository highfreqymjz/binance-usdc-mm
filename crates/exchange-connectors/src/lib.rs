//! Venue adapters around the single mm-core. No strategy or account defaults.
//!
//! `adapter`/`registry`/`adapters` form the extensible exchange connection
//! interface: a venue-neutral `ExecutionAdapter` contract plus a registry that
//! selects the implementation by config key. The shared core never imports any
//! venue protocol, auth or endpoint code.
pub mod adapter;
pub mod adapters;
pub mod auth;
pub mod capability;
pub mod execution;
pub mod instrument;
pub mod market;
pub mod network;
pub mod private;
pub mod registry;
pub mod rest;
pub use adapter::{
    AdapterContext, AdapterError, Capabilities, Command, CommandKind, CommandReceipt,
    ConnectionInfo, ExecutionAdapter, HealthStatus, Query, QueryResponse, Subscription,
};
pub use registry::{AdapterRegistry, default_registry};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
pub use trading_types::{Result, Units};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Venue {
    Kraken,
    Binance,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Live,
    Demo,
}
impl Venue {
    pub fn name(self) -> &'static str {
        match self {
            Self::Kraken => "kraken",
            Self::Binance => "binance",
        }
    }
    pub fn rest_host(self, env: Environment) -> &'static str {
        match (self, env) {
            (Self::Kraken, Environment::Live) => "futures.kraken.com",
            (Self::Kraken, Environment::Demo) => "demo-futures.kraken.com",
            (Self::Binance, Environment::Live) => "fapi.binance.com",
            (Self::Binance, Environment::Demo) => "demo-fapi.binance.com",
        }
    }
    pub fn websocket(self, env: Environment, symbol: &str) -> Result<(&'static str, String)> {
        validate_symbol(symbol)?;
        Ok(match (self, env) {
            (Self::Kraken, Environment::Live) => ("futures.kraken.com", "/ws/v1".into()),
            (Self::Kraken, Environment::Demo) => ("demo-futures.kraken.com", "/ws/v1".into()),
            (Self::Binance, Environment::Live) => (
                "fstream.binance.com",
                format!(
                    "/stream?streams={}@depth@100ms/{}@aggTrade/{}@markPrice@1s/{}@bookTicker",
                    symbol.to_ascii_lowercase(),
                    symbol.to_ascii_lowercase(),
                    symbol.to_ascii_lowercase(),
                    symbol.to_ascii_lowercase()
                ),
            ),
            (Self::Binance, Environment::Demo) => (
                "demo-fstream.binance.com",
                format!(
                    "/stream?streams={}@depth@100ms/{}@aggTrade/{}@markPrice@1s/{}@bookTicker",
                    symbol.to_ascii_lowercase(),
                    symbol.to_ascii_lowercase(),
                    symbol.to_ascii_lowercase(),
                    symbol.to_ascii_lowercase()
                ),
            ),
        })
    }
}
pub fn validate_symbol(s: &str) -> Result<()> {
    if s.is_empty() || s.len() > 64 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("invalid instrument identifier".into());
    }
    Ok(())
}
pub fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(crate) fn decimal(v: &serde_json::Value, scale: u8) -> Result<i64> {
    match v {
        serde_json::Value::String(s) => trading_types::atoms(s, scale),
        serde_json::Value::Number(n) => trading_types::atoms(&n.to_string(), scale),
        _ => Err("missing exact decimal".into()),
    }
}
pub(crate) fn wire_decimal(n: i64, scale: u8) -> Result<String> {
    if n < 0 || scale > 18 {
        return Err("invalid wire decimal".into());
    }
    let b = 10i64.pow(u32::from(scale));
    Ok(if scale == 0 {
        n.to_string()
    } else {
        format!("{}.{:0width$}", n / b, n % b, width = usize::from(scale))
    })
}

pub mod service;

pub mod reconcile;

pub mod history;

pub mod session;

pub mod account;

pub mod stream;

pub mod daemon;

pub mod control;
pub mod driver;

pub mod bootstrap;

pub mod history_facts;

pub mod auto_recovery;

pub mod watchdog;

pub mod broker;

pub mod observation_bridge;
