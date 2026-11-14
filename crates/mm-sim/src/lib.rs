//! Offline market simulator for the market-making kernel.
//!
//! Simulates own orders through a price-time book, delayed messages and
//! exact accounting. Three independent baselines and a calibrated reference
//! policy share the simulated command path. `recording::generate` serializes
//! QR-Hawkes or adversarial market paths as Binance frames; `production_replay`
//! sends them through the same production Session, Engine, admission, virtual
//! execution and canonical private-reply path as captured recordings. The
//! independent L3 simulator remains for counterfactual
//! baselines and market-impact experiments.
//!
//! Results describe the declared simulated world. Real-market calibration,
//! real order execution and economic acceptance require separate evidence.
//! This offline tool never authenticates or sends orders to a real venue.
//! Time is integer nanoseconds; rates are per second and converted once.

pub mod acceptance;
pub mod accounting;
pub mod book;
pub mod delivery;
pub mod economics;
pub mod evidence;
pub mod experiment;
pub mod l3_execution;
pub mod oracle;
pub mod passive_replay;
pub mod process;
pub mod production_replay;
pub mod recorded;
pub mod recording;
pub mod reference;
pub mod release_calibration;
pub mod runner;
pub mod scenarios;
pub mod stats;
pub mod strategy;
pub mod training_export;
pub mod venue;

#[cfg(test)]
mod sim_venue_e2e_tests;
#[cfg(test)]
#[path = "../../mm-core/tests/support/release_fixture.rs"]
pub(crate) mod test_release_fixture;

use mm_core::Result;
use serde::{Deserialize, Serialize};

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
