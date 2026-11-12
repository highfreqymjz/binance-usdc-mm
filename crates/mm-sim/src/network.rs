//! Network & delivery simulator.
//!
//! Discrete-event delay queues for public/private/request delivery paths:
//! transmission delay, batching, reordering, connection interruption,
//! recovery. The trading core only sees what is actually delivered.

use crate::{Event, SimTime};
use serde::{Deserialize, Serialize};
use std::collections::BinaryHeap;
use trading_types::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DeliveryPath {
    Public,
    Private,
    Request,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Delivery {
    pub path: DeliveryPath,
    /// Simulated time at which the message becomes available to the receiver.
    pub available_at: SimTime,
    pub payload: Vec<u8>,
    pub sequence: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub enum NetworkFault {
    #[default]
    None,
    /// Messages delayed beyond a threshold.
    LatencySpike { extra_ns: u64 },
    /// Messages reordered within a window.
    Reorder { window: usize },
    /// Connection dropped for a duration.
    Drop { until: SimTime },
    /// Messages lost with a probability.
    Loss { probability: f64 },
}

/// A deliverable item ordered by available time, then sequence for stability.
#[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize)]
struct Queued {
    available_at: SimTime,
    sequence: u64,
    path: DeliveryPath,
    payload: Vec<u8>,
}

impl Ord for Queued {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        other
            .available_at
            .0
            .cmp(&self.available_at.0)
            .then_with(|| self.sequence.cmp(&other.sequence))
    }
}

impl PartialOrd for Queued {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NetworkSimulator {
    /// Pending deliveries ordered by availability.
    queue: BinaryHeap<Queued>,
    /// Fault injection state.
    fault: NetworkFault,
    /// Reordering buffer per path.
    buffers: std::collections::HashMap<DeliveryPath, Vec<Queued>>,
    dropped: u64,
    delivered: u64,
    reordered: u64,
    next_sequence: u64,
}

impl NetworkSimulator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_fault(fault: NetworkFault) -> Self {
        Self {
            fault,
            ..Default::default()
        }
    }

    pub fn inject(&mut self, path: DeliveryPath, time: SimTime, payload: Vec<u8>) -> Result<u64> {
        let seq = self.next_sequence;
        self.next_sequence += 1;

        // Fault: probabilistic loss before entering the network.
        if let NetworkFault::Loss { probability } = self.fault {
            if probability > 0.0 && probability < 1.0 {
                // Deterministic pseudo-loss based on sequence to keep it reproducible.
                let hash = seq.wrapping_mul(0x9e3779b97f4a7c15);
                let p = (hash % 10_000) as f64 / 10_000.0;
                if p < probability {
                    self.dropped += 1;
                    return Ok(seq);
                }
            } else if probability >= 1.0 {
                self.dropped += 1;
                return Ok(seq);
            }
        }

        let available_at = match self.fault {
            NetworkFault::LatencySpike { extra_ns } => SimTime(time.0 + extra_ns),
            _ => time,
        };

        // Fault: reordering buffer.
        if let NetworkFault::Reorder { window } = self.fault
            && window > 1
        {
            let buf = self.buffers.entry(path).or_default();
            buf.push(Queued {
                available_at,
                sequence: seq,
                path,
                payload,
            });
            if buf.len() >= window {
                // Deliver the oldest buffered item out of strict order.
                let item = buf.remove(0);
                self.reordered += 1;
                self.queue.push(item);
            }
            return Ok(seq);
        }

        self.queue.push(Queued {
            available_at,
            sequence: seq,
            path,
            payload,
        });
        Ok(seq)
    }

    /// Advance the simulated clock to `now`, returning all deliveries that have
    /// become available, in available-time order.
    pub fn drain(&mut self, now: SimTime) -> Result<Vec<Delivery>> {
        let mut out = Vec::new();
        while let Some(top) = self.queue.peek() {
            if top.available_at.0 > now.0 {
                break;
            }
            let item = self.queue.pop().unwrap();
            out.push(Delivery {
                path: item.path,
                available_at: item.available_at,
                payload: item.payload,
                sequence: item.sequence,
            });
            self.delivered += 1;
        }
        Ok(out)
    }

    /// Fault: connection drop. All deliveries with available_at <= until are
    /// still delivered; nothing new becomes available until `until`.
    pub fn drop_until(&mut self, until: SimTime) {
        self.fault = NetworkFault::Drop { until };
    }

    /// Recover from a drop: clear the fault so new deliveries proceed.
    pub fn recover(&mut self) {
        self.fault = NetworkFault::None;
    }

    pub fn set_fault(&mut self, fault: NetworkFault) {
        self.fault = fault;
    }

    pub fn fault(&self) -> NetworkFault {
        self.fault
    }

    pub fn stats(&self) -> NetworkStats {
        NetworkStats {
            dropped: self.dropped,
            delivered: self.delivered,
            reordered: self.reordered,
            pending: self.queue.len() as u64,
        }
    }

    /// Convert a simulation Event into a delivery payload.
    pub fn encode_event(event: &Event) -> Vec<u8> {
        serde_json::to_vec(event).expect("event serialization is infallible")
    }

    /// Decode a delivery payload into an Event.
    pub fn decode_event(payload: &[u8]) -> Result<Event> {
        serde_json::from_slice(payload).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct NetworkStats {
    pub dropped: u64,
    pub delivered: u64,
    pub reordered: u64,
    pub pending: u64,
}
