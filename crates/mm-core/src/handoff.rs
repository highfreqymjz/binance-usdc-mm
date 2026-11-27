//! Shared monotonic clock and durable transport response types.
use crate::Result;
use serde::{Deserialize, Serialize};
pub trait MonotonicClock {
    fn now_ns(&mut self) -> Result<u64>;
    fn fencing_sample(&mut self) -> Result<crate::fencing::ClockSample>;
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    pub evidence_hash: String,
    pub payload: Vec<u8>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub command_id: u64,
    pub sent: bool,
    pub response: Option<Response>,
    pub uncertainty: Option<String>,
}
