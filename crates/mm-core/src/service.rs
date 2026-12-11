//! Venue-neutral durable admission for authenticated reads and safety renewals.
use crate::{
    Result,
    request_budget::{Costs, ManagedRequests, Purpose, TimeRange},
};
use serde::{Deserialize, Serialize};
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
    /// A handshake of the ordinary command connection (ws-fapi): the
    /// WebSocket API's own weight, reserved as protection.
    WsCommandHandshake,
    /// Its `session.logon` (Ed25519 keys only).
    WsCommandLogon,
    /// `order.status` on the command connection: the identity check of an
    /// ordinary command whose outcome is unknown, after a new connection.
    WsOrderStatus,
    /// An account snapshot read on the command connection (a light
    /// refresh's account or position read): the WebSocket API's own
    /// weight, a query like `QueryWeighted`.
    WsAccountRead,
}
impl Kind {
    pub fn is_query(self) -> bool {
        matches!(self, Self::QueryWeighted { .. } | Self::WsAccountRead)
    }
    /// Requests that cannot change venue state: account queries, public
    /// reads, WebSocket connects and messages (pings, subscriptions).
    pub fn reads_only(self) -> bool {
        matches!(self, Self::QueryWeighted { .. } | Self::PublicRead | Self::WsConnect | Self::WsMessage
            | Self::WsCommandHandshake | Self::WsCommandLogon | Self::WsOrderStatus | Self::WsAccountRead)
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
            for dimension in requests.budget.limits.keys() {
                if dimension.starts_with("x-mbx-used-weight-") {
                    if weight == 0 {
                        continue;
                    }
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
            Self::WsCommandHandshake => "ws_command_handshake",
            Self::WsCommandLogon => "ws_command_logon",
            Self::WsOrderStatus => "ws_order_status",
            Self::WsAccountRead => "ws_account_read",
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
    records: &mut imbl::OrdMap<u64, Record>,
    requests: &mut ManagedRequests,
    attempt: &Attempt,
    generation: Option<u64>,
) -> Result<()> {
    if records.contains_key(&attempt.id)
        || records.len() >= requests.budget.maximum_reservations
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
    records: &mut imbl::OrdMap<u64, Record>,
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
