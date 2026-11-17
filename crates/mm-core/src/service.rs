//! Venue-neutral durable admission for authenticated reads and safety renewals.
use crate::{
    Result,
    request_budget::{Costs, ManagedRequests, Purpose, TimeRange},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// Minimum REQUEST_WEIGHT consumption derived by the trusted connector
    /// from the exact endpoint/scope contract, in every matching window.
    QueryWeighted {
        weight: u64,
    },
    WsConnect,
    WsMessage,
    PublicRead,
    ListenKey,
    Deadman,
    /// `DELETE /fapi/v1/allOpenOrders`: every ordinary open order of the
    /// symbol (final design §13.2, a stop's sweep).
    CancelAllOrders,
    /// `DELETE /fapi/v1/algoOpenOrders`: every open conditional (algo)
    /// order of the symbol.
    CancelAllAlgoOrders,
}
impl Kind {
    pub fn is_query(self) -> bool {
        matches!(self, Self::QueryWeighted { .. })
    }
    /// Runtime reservations and protective footprint calculations share this
    /// exact cost derivation, including every configured weight window.
    pub fn costs(self, requests: &ManagedRequests) -> Result<Costs> {
        let mut costs = requests
            .command_costs
            .get(self.cost_key())
            .ok_or("missing service request costs")?
            .clone();
        if let Kind::QueryWeighted { weight } = self {
            if weight == 0 {
                return Err("zero endpoint request weight".into());
            }
            for dimension in requests.budget.limits.keys() {
                if dimension.starts_with("x-mbx-used-weight-") {
                    costs
                        .entry(dimension.clone())
                        .and_modify(|cost| *cost = (*cost).max(weight))
                        .or_insert(weight);
                }
            }
        }
        Ok(costs)
    }

    pub fn cost_key(self) -> &'static str {
        match self {
            Self::QueryWeighted { .. } => "query",
            Self::WsConnect => "ws_connect",
            Self::WsMessage => "ws_message",
            Self::PublicRead => "public_read",
            Self::ListenKey => "listen_key",
            Self::Deadman => "deadman",
            // Protective cancels: the same budget as an order cancel.
            Self::CancelAllOrders | Self::CancelAllAlgoOrders => "cancel",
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
    let costs = attempt.kind.costs(requests)?;
    let id = format!("service/{}", attempt.id);
    let version = requests.budget.version;
    // A message on an established WebSocket connection (a ping, a
    // subscription) is not a REST request: a REST throttle or ban cooldown
    // does not refuse it (`RequestBudget::reserve_with`), so it does not end
    // the public and private streams. A new connection still waits.
    let on_open_connection = attempt.kind == Kind::WsMessage;
    let serial = requests.budget.reserve_with(
        &id,
        version,
        costs,
        attempt.accounting_time,
        Purpose::Safety,
        on_open_connection,
    )?;
    requests.budget.begin_attempt_with(
        &id,
        version,
        serial,
        attempt.accounting_time,
        on_open_connection,
    )?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request_budget::{Costs, Limit, RequestBudget};

    #[test]
    fn endpoint_weight_applies_to_every_window_and_keeps_stricter_local_costs() {
        let limits = BTreeMap::from([
            (
                "x-mbx-used-weight-1m".into(),
                Limit {
                    capacity: 700,
                    window_ms: 60_000,
                },
            ),
            (
                "x-mbx-used-weight-10s".into(),
                Limit {
                    capacity: 100,
                    window_ms: 10_000,
                },
            ),
        ]);
        let mut requests = ManagedRequests {
            budget: RequestBudget::new(1, limits, 16, 16).unwrap(),
            command_costs: BTreeMap::from([(
                "query".into(),
                Costs::from([("x-mbx-used-weight-1m".into(), 40)]),
            )]),
        };
        let time = TimeRange {
            lower_ms: 1,
            upper_ms: 2,
        };
        requests
            .budget
            .reconcile(
                time,
                &[
                    crate::request_budget::CounterSnapshot {
                        dimension: "x-mbx-used-weight-1m".into(),
                        window_start_ms: 0,
                        used: 0,
                    },
                    crate::request_budget::CounterSnapshot {
                        dimension: "x-mbx-used-weight-10s".into(),
                        window_start_ms: 0,
                        used: 0,
                    },
                ],
            )
            .unwrap();
        requests.budget.open_exclusive_windows(time, 0).unwrap();
        requests
            .budget
            .protect(Costs::from([("x-mbx-used-weight-1m".into(), 50)]))
            .unwrap();
        let mut records = BTreeMap::new();
        let mut attempt = Attempt {
            id: 1,
            kind: Kind::QueryWeighted { weight: 30 },
            request_hash: "a".repeat(64),
            now_ns: 1,
            accounting_time: TimeRange {
                lower_ms: 1,
                upper_ms: 2,
            },
        };
        begin(&mut records, &mut requests, &attempt, None, 10).unwrap();
        let costs = &requests.budget.reservations["service/1"].costs;
        assert_eq!(costs["x-mbx-used-weight-1m"], 40);
        assert_eq!(costs["x-mbx-used-weight-10s"], 30);
        assert_eq!(requests.budget.protected["x-mbx-used-weight-1m"], 50);
        let before = serde_json::to_vec(&requests).unwrap();
        attempt.id = 2;
        attempt.kind = Kind::QueryWeighted { weight: 0 };
        assert!(begin(&mut records, &mut requests, &attempt, None, 10).is_err());
        assert_eq!(serde_json::to_vec(&requests).unwrap(), before);
        assert!(serde_json::from_str::<Kind>("\"Query\"").is_err());
        assert!(serde_json::from_str::<Kind>("{\"QueryWeighted\":{}}").is_err());
    }
}
