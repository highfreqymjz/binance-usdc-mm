//! Bounded history pagination. Preserve page proofs and reject stalled cursors;
//! completion describes only the requested retained range, never all-time history.
use crate::{
    Result, Venue,
    execution::{Binding, WireRequest},
    hash,
    rest::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
#[derive(Debug, Clone, Copy, Serialize, Deserialize, clap::ValueEnum)]
pub enum Kind {
    Fills,
    Cash,
    Orders,
}
/// Longest Binance time-range query (userTrades, allOrders).
/// <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Account-Trade-List>
pub const BINANCE_MAX_RANGE_MS: u64 = 7 * 86_400_000;
/// Binance keeps userTrades and income three months and allOrders 90 days.
/// Use 88 days so a calendar quarter of 89 days still has margin for skew.
pub const BINANCE_RETENTION_MS: u64 = 88 * 86_400_000;

/// Earliest time the venue still serves for every history kind used by
/// recovery. Kraken documents no retention limit; the operator bound applies.
pub fn retention_floor(venue: Venue, now_ms: u64) -> u64 {
    match venue {
        Venue::Binance => now_ms.saturating_sub(BINANCE_RETENTION_MS),
        Venue::Kraken => 0,
    }
}

/// Split [since, before) into contiguous ranges each accepted by `Pager::new`.
pub fn windows(venue: Venue, since_ms: u64, before_ms: u64) -> Result<Vec<(u64, u64)>> {
    if since_ms >= before_ms {
        return Err("invalid bounded history interval".into());
    }
    let step = match venue {
        Venue::Binance => BINANCE_MAX_RANGE_MS,
        Venue::Kraken => return Ok(vec![(since_ms, before_ms)]),
    };
    let mut out = Vec::new();
    let mut start = since_ms;
    while start < before_ms {
        let end = start.saturating_add(step).min(before_ms);
        out.push((start, end));
        start = end;
    }
    Ok(out)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pager {
    pub binding: Binding,
    pub kind: Kind,
    pub since_ms: u64,
    pub before_ms: u64,
    pub maximum_pages: usize,
    pub pages: usize,
    pub complete: bool,
    pub evidence_hashes: Vec<String>,
    next_id: Option<u64>,
    next_token: Option<String>,
    page: u64,
    seen_tokens: BTreeSet<String>,
    seen: BTreeMap<String, String>,
    account_uid: Option<String>,
}
impl Pager {
    pub fn new(
        binding: Binding,
        kind: Kind,
        since_ms: u64,
        before_ms: u64,
        maximum_pages: usize,
    ) -> Result<Self> {
        binding.validate()?;
        if since_ms >= before_ms || maximum_pages == 0 {
            return Err("invalid bounded history interval".into());
        }
        // Binance userTrades supports at most seven days per time-range query.
        if binding.venue == Venue::Binance && before_ms - since_ms > BINANCE_MAX_RANGE_MS {
            return Err("split Binance history into intervals of at most seven days".into());
        }
        Ok(Self {
            binding,
            kind,
            since_ms,
            before_ms,
            maximum_pages,
            pages: 0,
            complete: false,
            evidence_hashes: vec![],
            next_id: None,
            next_token: None,
            page: 1,
            seen_tokens: BTreeSet::new(),
            seen: BTreeMap::new(),
            account_uid: None,
        })
    }
    pub fn request(&self) -> Result<WireRequest> {
        if self.complete || self.pages >= self.maximum_pages {
            return Err("history complete or page budget exhausted".into());
        }
        let mut p = BTreeMap::new();
        let path = match (self.binding.venue, self.kind) {
            (Venue::Kraken, Kind::Fills | Kind::Orders) => {
                p.insert("since".into(), self.since_ms.to_string());
                p.insert("before".into(), self.before_ms.to_string());
                p.insert("sort".into(), "asc".into());
                p.insert("count".into(), "1000".into());
                p.insert(
                    "tradeable".into(),
                    self.binding.contract.identity.instrument.clone(),
                );
                if let Some(token) = &self.next_token {
                    p.insert("continuation_token".into(), token.clone());
                }
                if matches!(self.kind, Kind::Orders) {
                    "/api/history/v3/orders"
                } else {
                    "/api/history/v3/executions"
                }
            }
            (Venue::Kraken, Kind::Cash) => {
                p.insert("since".into(), self.since_ms.to_string());
                p.insert("before".into(), self.before_ms.to_string());
                p.insert("sort".into(), "asc".into());
                p.insert("count".into(), "1000".into());
                if let Some(id) = self.next_id {
                    p.insert("from".into(), id.to_string());
                }
                "/api/history/v3/account-log"
            }
            (Venue::Binance, Kind::Fills) => {
                p.insert(
                    "symbol".into(),
                    self.binding.contract.identity.instrument.clone(),
                );
                p.insert("limit".into(), "1000".into());
                if let Some(id) = self.next_id {
                    p.insert("fromId".into(), id.to_string());
                } else {
                    p.insert("startTime".into(), self.since_ms.to_string());
                    p.insert("endTime".into(), (self.before_ms - 1).to_string());
                }
                "/fapi/v1/userTrades"
            }
            (Venue::Binance, Kind::Orders) => {
                p.insert(
                    "symbol".into(),
                    self.binding.contract.identity.instrument.clone(),
                );
                p.insert("limit".into(), "1000".into());
                if let Some(id) = self.next_id {
                    p.insert("orderId".into(), id.to_string());
                } else {
                    p.insert("startTime".into(), self.since_ms.to_string());
                    p.insert("endTime".into(), (self.before_ms - 1).to_string());
                }
                "/fapi/v1/allOrders"
            }
            (Venue::Binance, Kind::Cash) => {
                // No `symbol`: the page does not say whether a symbol filter
                // keeps rows without a symbol (TRANSFER has `"symbol": ""`
                // in its example), and every row of the settlement asset
                // moves the wallet reconciled with the ledger.
                // `history_facts::cash` classifies each row.
                p.insert("startTime".into(), self.since_ms.to_string());
                p.insert("endTime".into(), (self.before_ms - 1).to_string());
                p.insert("limit".into(), "1000".into());
                p.insert("page".into(), self.page.to_string());
                "/fapi/v1/income"
            }
        };
        Ok(WireRequest {
            method: "GET".into(),
            path: path.into(),
            parameters: p,
        })
    }
    pub fn accept(&mut self, response: &Response) -> Result<Vec<Value>> {
        self.request()?;
        if !response.complete || response.status != 200 {
            return Err("incomplete/rejected history response".into());
        }
        let v: Value =
            serde_json::from_slice(&response.body).map_err(|_| "invalid history JSON")?;
        let mut next = self.clone();
        if self.binding.venue == Venue::Kraken {
            let account = v["accountUid"]
                .as_str()
                .ok_or("missing history account identity")?;
            if next.account_uid.as_deref().is_some_and(|s| s != account) {
                return Err("history account changed between pages".into());
            }
            next.account_uid = Some(account.into());
        }
        let rows = match (self.binding.venue, self.kind) {
            (Venue::Kraken, Kind::Fills | Kind::Orders) => v["elements"].as_array(),
            (Venue::Kraken, Kind::Cash) => v["logs"].as_array(),
            _ => v.as_array(),
        }
        .ok_or("missing history records")?;
        if rows.len() > 1000 {
            return Err("history page exceeds requested count".into());
        }
        let mut out = Vec::new();
        let mut max_id = None;
        let mut reached_end = false;
        for row in rows {
            let id = match (self.binding.venue, self.kind) {
                (Venue::Kraken, Kind::Fills | Kind::Orders) => row["uid"]
                    .as_str()
                    .ok_or("missing execution event id")?
                    .to_string(),
                (Venue::Binance, Kind::Cash) => format!(
                    "{}:{}",
                    row["incomeType"].as_str().ok_or("missing cash type")?,
                    row["tranId"].as_u64().ok_or("missing cash id")?
                ),
                _ => {
                    let id = if matches!(self.kind, Kind::Orders) {
                        row["orderId"].as_u64()
                    } else {
                        row["id"].as_u64()
                    }
                    .ok_or("missing history id")?;
                    if self.next_id.is_some_and(|n| id < n) {
                        return Err("regressed history id".into());
                    }
                    max_id = Some(max_id.map_or(id, |old: u64| old.max(id)));
                    id.to_string()
                }
            };
            if self.binding.venue == Venue::Binance {
                let t = row["time"].as_u64().ok_or("missing history time")?;
                if t >= self.before_ms {
                    reached_end = true;
                    continue;
                }
                // allOrders documents a time range but not whether it filters
                // on `time` (creation) or `updateTime`. An order created before
                // a watermark window but updated inside it is valid evidence.
                let latest = match self.kind {
                    Kind::Orders => row["updateTime"].as_u64().map_or(t, |u| u.max(t)),
                    _ => t,
                };
                if latest < self.since_ms {
                    return Err("history outside lower time bound".into());
                }
            }
            let digest = hash(
                serde_json::to_string(row)
                    .map_err(|e| e.to_string())?
                    .as_bytes(),
            );
            if let Some(old) = next.seen.get(&id) {
                if old != &digest {
                    return Err("conflicting historical identity".into());
                }
            } else {
                next.seen.insert(id, digest);
                out.push(row.clone());
            }
        }
        match (self.binding.venue, self.kind) {
            (Venue::Kraken, Kind::Fills | Kind::Orders) => {
                let body = v["continuationToken"].as_str().filter(|s| !s.is_empty());
                let header = response
                    .continuation_token
                    .as_deref()
                    .filter(|s| !s.is_empty());
                if body.is_some() && header.is_some() && body != header {
                    return Err("history continuation proofs disagree".into());
                }
                if let Some(token) = header.or(body) {
                    if !next.seen_tokens.insert(token.into()) || token.len() > 8192 {
                        return Err("history cursor stalled or oversized".into());
                    }
                    next.next_token = Some(token.into());
                } else {
                    next.complete = true;
                }
            }
            (Venue::Binance, Kind::Cash) => {
                next.complete = rows.len() < 1000;
                next.page = next.page.checked_add(1).ok_or("history page overflow")?;
            }
            _ => {
                next.complete = rows.len() < 1000 || reached_end;
                if !next.complete {
                    next.next_id = Some(
                        max_id
                            .ok_or("full history page lacks progress")?
                            .checked_add(1)
                            .ok_or("history id overflow")?,
                    );
                }
            }
        }
        if !next.complete && out.is_empty() {
            return Err("history pagination made no progress".into());
        }
        next.pages += 1;
        next.evidence_hashes.push(hash(&response.body));
        *self = next;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn binance_ranges_are_split_at_seven_days() {
        let w = BINANCE_MAX_RANGE_MS;
        assert_eq!(
            windows(Venue::Binance, 10, 10 + w).unwrap(),
            vec![(10, 10 + w)]
        );
        assert_eq!(
            windows(Venue::Binance, 10, 11 + w).unwrap(),
            vec![(10, 10 + w), (10 + w, 11 + w)]
        );
        assert_eq!(
            windows(Venue::Kraken, 10, 10 + 5 * w).unwrap(),
            vec![(10, 10 + 5 * w)]
        );
        assert!(windows(Venue::Binance, 10, 10).is_err());
        assert_eq!(retention_floor(Venue::Kraken, 5), 0);
        assert_eq!(retention_floor(Venue::Binance, 5), 0);
    }

    fn binance_binding() -> Binding {
        let v: Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        serde_json::from_value(v["binding"].clone()).unwrap()
    }

    fn page(rows: Value) -> Response {
        Response {
            continuation_token: None,
            complete: true,
            status: 200,
            body: serde_json::to_vec(&rows).unwrap(),
            retry_after_seconds: None,
            counters: Default::default(),
        }
    }

    #[test]
    fn pre_window_order_updated_inside_window_is_accepted() {
        let b = binance_binding();
        let symbol = b.contract.identity.instrument.clone();
        let since = 1_000_000;
        let order = |id: u64, time: u64, update: u64| json_order(&symbol, id, time, update);
        let mut pager = Pager::new(b.clone(), Kind::Orders, since, since + 1000, 1).unwrap();
        let rows = pager
            .accept(&page(Value::Array(vec![order(1, since - 500, since + 10)])))
            .unwrap();
        assert_eq!(rows.len(), 1);
        // Neither creation nor update inside the window: not this range's data.
        let mut pager = Pager::new(b.clone(), Kind::Orders, since, since + 1000, 1).unwrap();
        assert!(
            pager
                .accept(&page(Value::Array(vec![order(2, since - 500, since - 1)])))
                .is_err()
        );
        // Trades keep the strict event-time bound.
        let mut pager = Pager::new(b, Kind::Fills, since, since + 1000, 1).unwrap();
        assert!(
            pager
                .accept(&page(serde_json::json!([{"id": 1, "time": since - 1}])))
                .is_err()
        );
    }

    fn json_order(symbol: &str, id: u64, time: u64, update: u64) -> Value {
        serde_json::json!({"symbol": symbol, "orderId": id, "time": time, "updateTime": update})
    }
}
