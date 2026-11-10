//! Venue-neutral durable admission for authenticated reads and safety renewals.
use crate::{
    Result,
    request_budget::{ManagedRequests, Purpose, TimeRange},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    Query,
    WsConnect,
    WsMessage,
    PublicRead,
    ListenKey,
    Deadman,
}
impl Kind {
    pub fn cost_key(self) -> &'static str {
        match self {
            Self::Query => "query",
            Self::WsConnect => "ws_connect",
            Self::WsMessage => "ws_message",
            Self::PublicRead => "public_read",
            Self::ListenKey => "listen_key",
            Self::Deadman => "deadman",
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attempt {
    pub id: u64,
    pub kind: Kind,
    pub request_hash: String,
    pub now_ns: u64,
    pub accounting_time: TimeRange,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub attempt: Attempt,
    pub serial: u64,
    pub deadman_generation: Option<u64>,
    pub evidence_hash: Option<String>,
    pub unknown: bool,
}
pub fn begin(
    records: &mut BTreeMap<u64, Record>,
    requests: &mut ManagedRequests,
    attempt: &Attempt,
    generation: Option<u64>,
    maximum: usize,
) -> Result<()> {
    if records.contains_key(&attempt.id)
        || records.len() >= maximum
        || attempt.request_hash.len() != 64
        || !attempt.request_hash.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err("invalid or reused service intent".into());
    }
    let costs = requests
        .command_costs
        .get(attempt.kind.cost_key())
        .ok_or("missing service request costs")?
        .clone();
    let id = format!("service/{}", attempt.id);
    let version = requests.budget.version;
    let serial = requests.budget.reserve(
        &id,
        version,
        costs,
        attempt.accounting_time,
        Purpose::Safety,
    )?;
    requests
        .budget
        .begin_attempt(&id, version, serial, attempt.accounting_time)?;
    records.insert(
        attempt.id,
        Record {
            attempt: attempt.clone(),
            serial,
            deadman_generation: generation,
            evidence_hash: None,
            unknown: false,
        },
    );
    Ok(())
}
pub fn finish(
    records: &mut BTreeMap<u64, Record>,
    requests: &mut ManagedRequests,
    id: u64,
    evidence: Option<&str>,
) -> Result<()> {
    let record = records.get_mut(&id).ok_or("unknown service intent")?;
    if record.evidence_hash.is_some() {
        return Err("service intent already completed".into());
    }
    let key = format!("service/{id}");
    if let Some(hash) = evidence {
        if hash.len() != 64 || !hash.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err("invalid service evidence".into());
        }
        requests.budget.resolve(&key, record.serial)?;
        record.evidence_hash = Some(hash.into());
        record.unknown = false;
    } else {
        requests.budget.mark_unknown(&key, record.serial)?;
        record.unknown = true;
    }
    Ok(())
}
