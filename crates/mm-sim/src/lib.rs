//! Offline Market Simulation & Validation Engine.
//!
//! Three complementary environments (Historical Replay / Synthetic Exchange /
//! Fault Injection) that cannot substitute for each other. All random streams
//! use `rand_chacha` with fixed seeds for reproducibility. This crate is an
//! offline research tool: it is not part of the production trading binary and
//! does not authenticate, connect to venues, or send orders.
//!
//! See FINAL_SYSTEM_DESIGN chapter 14 for the three proofs this engine targets:
//! engineering correctness, decision correctness, and economic effectiveness.

pub mod acceptance;
pub mod accounting;
pub mod book;
pub mod delivery;
pub mod economics;
pub mod evidence;
pub mod experiment;
pub mod feed;
pub mod generators;
pub mod matching;
pub mod network;
pub mod oracle;
pub mod process;
pub mod runner;
pub mod scenarios;
pub mod stats;
pub mod strategy;
pub mod venue;
pub mod world;

use serde::{Deserialize, Serialize};
use trading_types::Result;

/// Reproducible, simulation-local clock in nanoseconds.
#[derive(
    Debug, Clone, Copy, Default, Hash, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize,
)]
pub struct SimTime(pub u64);

/// Nanoseconds per second; the only place the simulator converts units of time.
pub const NANOS_PER_SECOND: u64 = 1_000_000_000;

impl SimTime {
    pub fn nanos(self) -> u64 {
        self.0
    }
    /// Seconds as `f64`, for rate models whose parameters are per second.
    pub fn seconds(self) -> f64 {
        self.0 as f64 / NANOS_PER_SECOND as f64
    }
    /// The integer nanosecond nearest to `seconds` (a model time in seconds).
    pub fn from_seconds(seconds: f64) -> Result<Self> {
        seconds_to_ns(seconds).map(SimTime)
    }
}

/// Converts a model time or waiting time in seconds to whole nanoseconds,
/// rounding to nearest. Rates in the generators are per second, so their
/// exponential waiting times are seconds; this is the one conversion.
pub fn seconds_to_ns(seconds: f64) -> Result<u64> {
    if !seconds.is_finite() || seconds < 0.0 {
        return Err("time in seconds must be finite and nonnegative".into());
    }
    let ns = (seconds * NANOS_PER_SECOND as f64).round();
    if ns >= u64::MAX as f64 {
        return Err("time in seconds overflows the nanosecond clock".into());
    }
    Ok(ns as u64)
}

#[cfg(test)]
mod time_tests {
    use super::*;

    #[test]
    fn seconds_convert_to_nanoseconds_once() {
        assert_eq!(seconds_to_ns(0.0).unwrap(), 0);
        assert_eq!(seconds_to_ns(0.02).unwrap(), 20_000_000);
        assert_eq!(seconds_to_ns(1.0).unwrap(), NANOS_PER_SECOND);
        assert_eq!(seconds_to_ns(60.0).unwrap(), 60_000_000_000);
        assert_eq!(seconds_to_ns(1.4e-9).unwrap(), 1);
        assert!(seconds_to_ns(-1e-12).is_err());
        assert!(seconds_to_ns(f64::NAN).is_err());
        assert!(seconds_to_ns(f64::INFINITY).is_err());
        assert!(seconds_to_ns(1e12).is_err());
        assert_eq!(SimTime::from_seconds(2.5).unwrap().seconds(), 2.5);
    }
}

/// One discrete simulation event. `t` is the simulated match clock, not the
/// network delivery time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Event {
    pub t: SimTime,
    pub kind: EventKind,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    Add,
    Cancel,
    Amend,
    Trade,
    LevelExhausted,
    TraderArrival,
    TraderEffective,
}

/// Simulation budget, shared across kernels for deterministic resource bounds.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Budget {
    pub events: usize,
    pub paths: usize,
    pub states: usize,
    pub tolerance: f64,
}

impl Budget {
    pub fn validate(&self) -> Result<()> {
        if self.events == 0 || self.paths == 0 || self.states == 0 || self.tolerance <= 0.0 {
            return Err("invalid simulation budget".into());
        }
        Ok(())
    }
}
