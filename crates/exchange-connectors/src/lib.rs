//! Binance USD-M connector for mm-core.
/// The git commit this binary was built from (`build.rs`).
pub const SOURCE_COMMIT: &str = env!("MM_SOURCE_COMMIT");
/// The tree had no changes or untracked files when it was built.
pub const SOURCE_CLEAN: bool = matches!(env!("MM_SOURCE_CLEAN").as_bytes(), b"true");
#[cfg(not(any(target_os = "linux", test)))]
compile_error!("The trading runtime requires a Linux target.");

pub mod auth;
pub mod execution;
pub mod instrument;
pub mod market;
pub mod network;
pub mod outcome;
pub mod private;
pub mod rest;
pub mod runlog;
pub mod stage_marks;
pub mod protocol;
pub use mm_core::rules::{LimitRules, PriceBand};
pub use mm_core::{Result, Units, atoms, wide_atoms};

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
    pub fn public_websocket_routes(self, symbol: &str) -> Result<Vec<(&'static str, String)>> {
        validate_symbol(symbol)?;
        let s = symbol.to_ascii_lowercase();
        Ok(vec![
            (
                self.websocket_host(),
                format!("/public/stream?streams={s}@depth@100ms/{s}@bookTicker"),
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
    pub(crate) fn private_websocket_route(self, key: &str) -> (&'static str, String) {
        (self.websocket_host(), format!("/private/ws/{key}"))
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
    digest_hex(&Sha256::digest(bytes).into())
}

// Stream the same compact JSON bytes as to_vec/to_string without retaining
// a second copy of a history page or account proof.
fn json_digest(value: &(impl Serialize + ?Sized)) -> Result<[u8; 32]> {
    let mut digest = Sha256::new();
    serde_json::to_writer(&mut digest, value).map_err(|e| e.to_string())?;
    Ok(digest.finalize().into())
}

fn digest_prefix(digest: &[u8; 32]) -> u64 {
    u64::from_be_bytes(digest[..8].try_into().expect("SHA-256 prefix"))
}

fn json_hash(value: &(impl Serialize + ?Sized)) -> Result<String> {
    Ok(digest_hex(&json_digest(value)?))
}

// Keep the evidence encoding identical for raw bodies and canonical events.
fn append_digest_hex(out: &mut String, digest: &[u8; 32]) {
    const PAIRS: [[u8; 2]; 256] = {
        let hex = b"0123456789abcdef";
        let mut pairs = [[0; 2]; 256];
        let mut i = 0;
        while i < 256 {
            pairs[i] = [hex[i >> 4], hex[i & 15]];
            i += 1;
        }
        pairs
    };
    let mut bytes = [0; 64];
    for (pair, &byte) in bytes.chunks_exact_mut(2).zip(digest) {
        pair.copy_from_slice(&PAIRS[usize::from(byte)]);
    }
    out.push_str(std::str::from_utf8(&bytes).expect("hex alphabet is ASCII"));
}

fn digest_hex(digest: &[u8; 32]) -> String {
    let mut out = String::with_capacity(64);
    append_digest_hex(&mut out, digest);
    out
}

#[test]
fn evidence_encoding_matches_lower_hex() {
    for i in 0..=255u8 {
        assert_eq!(hash(&[i]), format!("{:x}", Sha256::digest([i])));
    }
}
// serde_json's arbitrary_precision feature retains the exact numeric text.
fn scalar_text(value: &serde_json::Value) -> Option<&str> {
    match value {
        serde_json::Value::String(s) => Some(s),
        serde_json::Value::Number(n) => Some(n.as_str()),
        _ => None,
    }
}

pub(crate) fn decimal(v: &serde_json::Value, scale: u8) -> Result<i64> {
    mm_core::atoms(scalar_text(v).ok_or("missing exact decimal")?, scale)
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
pub mod research;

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
pub mod command_link;


/// The Trader learns, publishes and recovers model epochs in process.
pub mod model_lifecycle;
/// Read-only operating-period reconciliation from opening inventory to a flat close.
pub mod operating_report;
/// Quote coverage, gap attribution, latency, resources and booked
/// economics of the running Trader, per window (#408).
pub mod operating_metrics;
mod learning_window;
mod wake;

/// Give each active producer one chance, then yield if another average
/// item would consume the rest of this turn. Recompute on every handoff.
fn batch_due(start: std::time::Instant, completed: usize, budget: std::time::Duration) -> bool {
    if completed == 0 { return false; }
    let elapsed = start.elapsed();
    let remaining = budget.saturating_sub(elapsed);
    elapsed.as_nanos() >= remaining.as_nanos().saturating_mul(completed as u128)
}
