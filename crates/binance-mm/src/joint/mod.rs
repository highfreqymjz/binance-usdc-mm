//! Joint inference and control. Prices/quantities are integer ticks/lots inside this
//! model; conversion to exchange atoms is explicit at the boundary. Model output
//! is not execution authorization. All resource truncations are reported or fail.
pub mod adaptive;
pub mod artifact;
pub mod compute;
pub mod control;
pub mod core;
pub mod ctmc;
pub mod hawkes;
pub mod inference;
pub mod job;
pub mod latency;
pub mod market;
pub mod mpc;
pub mod numeric;
pub mod pomdp;
pub mod queue_filter;
pub mod reachability;
pub mod training;

use binance_protocol::Result;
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
