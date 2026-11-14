//! Joint inference and control. Prices/quantities are integer ticks/lots inside this
//! model; conversion to exchange atoms is explicit at the boundary. Model output
//! is not execution authorization. All resource truncations are reported or fail.
pub mod adverse_selection;
pub mod control;
pub mod ctmc;
pub mod evidence;
pub mod hawkes;
pub mod latency;
pub mod market;
pub mod mpc;
pub mod numeric;
#[cfg(any(feature = "offline-model-tools", test))]
pub mod observable;
#[cfg(any(feature = "offline-model-tools", test))]
pub mod smdp;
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

pub mod controller;

pub mod qvi;

pub mod belief_qvi;

pub mod qvi_runtime;

pub mod wealth;

pub mod queue_lift;

pub mod execution_lift;

pub mod compile;

pub mod certificate;

#[cfg(any(feature = "offline-model-tools", test))]
pub mod observed_training;

#[cfg(any(feature = "offline-model-tools", test))]
pub mod fitting;

#[cfg(any(feature = "offline-model-tools", test))]
pub mod job;

pub mod parametric;
