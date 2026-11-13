//! Offline Market Simulation & Validation Engine.
//!
//! **Not evidence of anything (audit 2026-11-12, item 6 / B6).** This crate
//! does not place its own orders (`net_increment` is identically
//! `-start_wealth`), its baselines are fabricated (Simple Maker and
//! Inventory Sensitive are fixed fractions, 0.5x and 0.7x, of the QVI mean),
//! taker direction is a coin flip with no adverse selection, and every path
//! shares one seed. Its output must not be used as acceptance, stage-gate or
//! profitability evidence. Paired baselines on recorded data are
//! `exchange-connectors paired-baseline`; adverse selection is
//! `exchange-connectors markout-estimate`.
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
pub mod economics;
pub mod evidence;
pub mod experiment;
pub mod feed;
pub mod generators;
pub mod matching;
pub mod network;
pub mod oracle;
pub mod scenarios;
pub mod world;

use serde::{Deserialize, Serialize};
use trading_types::Result;

/// Reproducible, simulation-local clock in nanoseconds.
#[derive(Debug, Clone, Copy, Default, Hash, PartialEq, Eq, Serialize, Deserialize)]
pub struct SimTime(pub u64);

impl SimTime {
    pub fn nanos(self) -> u64 {
        self.0
    }
    pub fn seconds(self) -> f64 {
        self.0 as f64 / 1_000_000_000.0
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
