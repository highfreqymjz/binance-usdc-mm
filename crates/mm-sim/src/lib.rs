//! Offline market simulator for the market-making kernel.
//!
//! A simulated venue (L3 price-time book, official reference and mark),
//! exogenous market processes that drive it (G1: mm-core's production
//! QR-Hawkes law; G3: a different, adversarial model family), a feed and
//! network that deliver public and private messages with latency and faults,
//! strategies that decide only from delivered messages, exact accounting on
//! mm-core's ledger, small-sample statistics and a finite-horizon reference
//! solution.
//!
//! What its results mean: they are evidence that the model's machinery is
//! internally consistent and of how simple rules behave in simulated
//! worlds. They are not evidence of real profit; that needs real-market
//! calibration and real order experiments. The production decision entry is
//! not wired into the simulator yet (see `strategy`).
//!
//! The crate is an offline tool: it does not authenticate, connect to
//! venues or send orders. Time is integer nanoseconds throughout; rates in
//! the models are per second and are converted once ([`seconds_to_ns`]).

pub mod acceptance;
pub mod accounting;
pub mod book;
pub mod delivery;
pub mod economics;
pub mod evidence;
pub mod experiment;
pub mod oracle;
pub mod process;
pub mod reference;
pub mod runner;
pub mod scenarios;
pub mod stats;
pub mod strategy;
pub mod venue;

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
