//! Venue adapters around the single mm-core. No strategy or account defaults.
//!
//! `adapter`/`registry`/`adapters` form the extensible exchange connection
//! interface: a venue-neutral `ExecutionAdapter` contract plus a registry that
//! selects the implementation by config key. The shared core never imports any
//! venue protocol, auth or endpoint code.
pub mod adapter;
pub mod adapters;
pub mod alerts;
pub mod auth;
pub mod capability;
pub mod execution;
pub mod fees;
pub mod instrument;
pub mod market;
pub mod network;
pub mod outcome;
pub mod private;
pub mod registry;
pub mod rest;
pub mod runlog;
pub use adapter::{ExecutionAdapter, ProtocolBinding};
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
    /// Public market-data WebSocket connections of one stream worker, in
    /// connect order. Binance USDⓈ-M serves high-frequency book data on the
    /// `/public` route and regular market data on `/market`; an unrouted
    /// connection receives `/public` data only, so a mark-price stream there
    /// would stay silent.
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams>
    pub fn public_websocket_routes(
        self,
        env: Environment,
        symbol: &str,
    ) -> Result<Vec<(&'static str, String)>> {
        validate_symbol(symbol)?;
        let s = symbol.to_ascii_lowercase();
        Ok(match self {
            Self::Kraken => vec![(self.websocket_host(env), "/ws/v1".into())],
            Self::Binance => vec![
                (
                    self.websocket_host(env),
                    format!("/public/stream?streams={s}@depth@100ms/{s}@bookTicker"),
                ),
                (
                    self.websocket_host(env),
                    format!("/market/stream?streams={s}@aggTrade/{s}@markPrice@1s"),
                ),
            ],
        })
    }
    /// The private (user data) connection. Binance carries the listen key in
    /// the path of the `/private` route; Kraken authenticates in band.
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Connect>
    pub fn private_websocket_route(
        self,
        env: Environment,
        listen_key: Option<&str>,
    ) -> Result<(&'static str, String)> {
        match (self, listen_key) {
            (Self::Kraken, None) => Ok((self.websocket_host(env), "/ws/v1".into())),
            (Self::Binance, Some(key))
                if !key.is_empty()
                    && key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
            {
                Ok((self.websocket_host(env), format!("/private/ws/{key}")))
            }
            _ => Err("invalid private stream route".into()),
        }
    }
    pub fn websocket_host(self, env: Environment) -> &'static str {
        match (self, env) {
            (Self::Kraken, Environment::Live) => "futures.kraken.com",
            (Self::Kraken, Environment::Demo) => "demo-futures.kraken.com",
            (Self::Binance, Environment::Live) => "fstream.binance.com",
            (Self::Binance, Environment::Demo) => "demo-fstream.binance.com",
        }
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
pub mod account_check;
pub mod experiment_log;

pub mod stream;

pub mod daemon;

pub(crate) mod clock_check;
pub mod control;
pub mod driver;
pub(crate) mod signals;

pub mod bootstrap;

pub mod history_facts;

pub mod auto_recovery;

pub mod request_load;

pub mod watchdog;

pub mod broker;

pub mod observation_bridge;

pub mod wal_bench;

pub mod binance_recording;
pub mod evidence_report;
pub mod passive_replay;
pub mod release_calibration;
pub mod release_template;
pub mod sim_replay;
pub mod training_export;

#[cfg(test)]
mod driver_e2e_tests;
#[cfg(test)]
mod production_entry_tests;
#[cfg(test)]
mod sim_venue_e2e_tests;
#[cfg(test)]
mod venue_double;
