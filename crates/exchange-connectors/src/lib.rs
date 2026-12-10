//! Venue adapters around the single mm-core. No strategy or account defaults.
//!
//! The configured `Venue` selects the production Binance `ExecutionAdapter`.
/// The git commit this binary was built from (`build.rs`).
pub const SOURCE_COMMIT: &str = env!("MM_SOURCE_COMMIT");
/// The tree had no changes or untracked files when it was built.
pub const SOURCE_CLEAN: bool = matches!(env!("MM_SOURCE_CLEAN").as_bytes(), b"true");
pub mod adapter;
pub mod adapters;
pub mod auth;
pub mod execution;
pub mod fees;
pub mod instrument;
pub mod market;
pub mod network;
pub mod outcome;
pub mod private;
pub mod rest;
pub mod runlog;
pub mod stage_marks;
pub use adapter::ExecutionAdapter;
pub mod protocol;
pub use mm_core::rules::{LimitRules, PriceBand};
pub use mm_core::{Result, Units, atoms, wide_atoms};

/// Shared erased-serde Json trait, used to compare serde_json values across
/// modules without tying them to a concrete type.
pub trait Json {
    fn json(&self) -> serde_json::Value;
}
impl<T: serde::Serialize> Json for T {
    fn json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Venue {
    Binance,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Environment {
    Live,
}
impl Environment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
        }
    }
}
impl Venue {
    pub(crate) fn execution_adapter(self) -> &'static dyn ExecutionAdapter {
        match self {
            Self::Binance => &adapters::binance::BinanceAdapter,
        }
    }
    pub fn name(self) -> &'static str {
        "binance"
    }
    pub fn rest_host(self) -> &'static str {
        "fapi.binance.com"
    }
    /// Public market-data WebSocket connections of one stream worker, in
    /// connect order. Binance USDⓈ-M serves high-frequency book data on the
    /// `/public` route and regular market data on `/market`; an unrouted
    /// connection receives `/public` data only, so a mark-price stream there
    /// would stay silent.
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/websocket-market-streams>
    pub fn public_websocket_routes(
        self,
        symbol: &str,
        reference_market: Option<&str>,
    ) -> Result<Vec<(&'static str, String)>> {
        validate_symbol(symbol)?;
        let s = symbol.to_ascii_lowercase();
        let reference = if let Some(reference) = reference_market {
            validate_symbol(reference)?;
            if reference.eq_ignore_ascii_case(symbol) { return Err("self reference market".into()); }
            format!("/{}@bookTicker", reference.to_ascii_lowercase())
        } else { String::new() };
        Ok(vec![
            (
                self.websocket_host(),
                format!("/public/stream?streams={s}@depth@100ms/{s}@bookTicker{reference}"),
            ),
            (
                self.websocket_host(),
                format!("/market/stream?streams={s}@aggTrade/{s}@markPrice@1s"),
            ),
        ])
    }
    /// The private (user data) connection. Binance carries the listen key in
    /// the path of the `/private` route.
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Connect>
    pub fn private_websocket_route(
        self,
        listen_key: Option<&str>,
    ) -> Result<(&'static str, String)> {
        let key = listen_key.ok_or("missing Binance listen key")?;
        if !key.is_empty()
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            Ok((self.websocket_host(), format!("/private/ws/{key}")))
        } else {
            Err("invalid Binance listen key".into())
        }
    }
    fn websocket_host(self) -> &'static str {
        "fstream.binance.com"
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
        serde_json::Value::String(s) => mm_core::atoms(s, scale),
        serde_json::Value::Number(n) => mm_core::atoms(&n.to_string(), scale),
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

pub mod binance_history;

pub mod session;

pub mod binance_account;

pub mod status_server;
pub mod stream;

pub mod daemon;

pub(crate) mod clock_check;
pub mod control;
pub mod driver;
pub(crate) mod signals;

pub mod bootstrap;

pub mod binance_history_facts;

pub mod auto_recovery;

pub mod binance_request_load;

pub mod watchdog;

pub mod broker;
pub(crate) mod command_link;


/// The Trader's model lifecycle: install the model and control snapshot the
/// independent control Learner publishes; retire and recover epochs.
pub mod model_lifecycle;
/// Read-only operating-period reconciliation between two flat cuts.
pub mod operating_report;
/// Quote coverage, gap attribution, latency, resources and booked
/// economics of the running Trader, per window (#408).
pub mod operating_metrics;
mod learning_window;
#[cfg(test)]
mod engine_rig;
mod wake;
