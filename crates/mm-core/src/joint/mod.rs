//! Joint inference and control. Prices/quantities are integer ticks/lots inside this
//! model; conversion to exchange atoms is explicit at the boundary. Model output
//! is not execution authorization. All resource truncations are reported or fail.
pub mod action_domain;
pub mod adverse_selection;
pub mod control;
pub mod generated;
pub mod hawkes;
pub mod key_bytes;
pub mod latency;
pub mod market;
pub mod numeric;
pub mod statistics;

use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Budget {
    pub events: usize,
    pub states: usize,
    pub iterations: usize,
    pub tolerance: f64,
}
impl Budget {
    pub fn validate(&self) -> Result<()> {
        if self.events == 0
            || self.states == 0
            || self.iterations == 0
            || !self.tolerance.is_finite()
            || !(0.0..1.0).contains(&self.tolerance)
            || self.tolerance == 0.0
        {
            return Err("invalid numerical resource/error budget".into());
        }
        Ok(())
    }
}

pub mod build_stage;
pub mod controller;
pub mod shared;
pub mod online;

pub mod qvi;

pub mod belief_qvi;

pub mod qvi_runtime;

pub mod wealth;

pub mod queue_lift;

pub mod compile;

#[cfg(feature = "offline-model-tools")]
pub mod observed_training;

#[cfg(feature = "offline-model-tools")]
pub mod fitting;

pub mod parametric;
