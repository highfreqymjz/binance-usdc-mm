//! Normalized causal input to the shared kernel. Venue wire parsers live outside
//! this boundary. Frames preserve source order and evidence identities in WAL.
use crate::{
    Result,
    engine::{AccountHealth, Receipt},
    facts,
    joint::{belief_qvi::Propagation, control::Delivered, controller::Identity},
    ledger::Trade,
    request_budget,
};
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Fact {
    OfficialMark(facts::OfficialMark),
    ReferencePrice(facts::OfficialMark),
    PublicTrade(facts::PublicTrade),
    Ticker(facts::Ticker),
    BookSnapshot(facts::Snapshot),
    BookDelta(facts::Delta),
    BookInvalid(String),
    Fill {
        order_id: u64,
        trade: Trade,
    },
    Receipt(Receipt),
    Cash {
        id: String,
        delta: i128,
    },
    Health(AccountHealth),
    SystemHealth(crate::health::SystemHealth),
    RequestCounters {
        time: request_budget::TimeRange,
        counters: Vec<request_budget::CounterSnapshot>,
    },
    Deadman {
        generation: u64,
        countdown_ms: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContinuousObservation {
    pub flow_id: String,
    pub label: Option<String>,
    pub options: Propagation,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Frame {
    pub identity: Identity,
    pub source: String,
    pub sequence: u64,
    pub receive_ns: u64,
    pub evidence_hash: String,
    pub facts: Vec<Fact>,
    pub delivered: Option<Delivered>,
    pub continuous: Option<ContinuousObservation>,
}
impl Frame {
    pub fn validate(&self, maximum_facts: usize) -> Result<()> {
        self.identity.validate()?;
        if self.source.is_empty()
            || self.sequence == 0
            || self.evidence_hash.len() != 64
            || !self.evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
            || self.facts.len() > maximum_facts
            || self.continuous.is_some() && self.delivered.is_none()
        {
            return Err("invalid normalized evidence frame".into());
        }
        if let Some(d) = &self.delivered {
            let nanos = d.time * 1e9;
            if !nanos.is_finite() || (nanos - self.receive_ns as f64).abs() > 1e-3 {
                return Err("frame delivery clock mismatch".into());
            }
        }
        Ok(())
    }
}
