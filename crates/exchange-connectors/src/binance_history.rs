//! Bounded history pagination. Preserve page proofs and reject stalled cursors;
//! completion describes only the requested retained range, never all-time history.
use crate::{
    Result,
    execution::{Binding, WireRequest},
    hash,
    rest::Response,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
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
/// recovery.
pub fn binance_retention_floor(now_ms: u64) -> u64 {
    now_ms.saturating_sub(BINANCE_RETENTION_MS)
}

/// Split [since, before) into contiguous ranges each accepted by `Pager::new`.
pub fn binance_windows(since_ms: u64, before_ms: u64) -> Result<Vec<(u64, u64)>> {
    if since_ms >= before_ms {
        return Err("invalid bounded history interval".into());
    }
    let step = BINANCE_MAX_RANGE_MS;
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
    /// Binance income: inclusive [startTime, endTime] ranges still to read,
    /// the next one last. The endpoint has no page cursor.
    cash_ranges: Vec<(u64, u64)>,
    seen: BTreeMap<String, String>,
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
        if before_ms - since_ms > BINANCE_MAX_RANGE_MS {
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
            cash_ranges: vec![(since_ms, before_ms - 1)],
            seen: BTreeMap::new(),
        })
    }
    pub fn request(&self) -> Result<WireRequest> {
        if self.complete || self.pages >= self.maximum_pages {
            return Err("history complete or page budget exhausted".into());
        }
        let mut p = BTreeMap::new();
        let path = match self.kind {
            Kind::Fills => {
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
            Kind::Orders => {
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
            Kind::Cash => {
                // No `symbol`: the page does not say whether a symbol filter
                // keeps rows without a symbol (TRANSFER has `"symbol": ""`
                // in its example), and every row of the settlement asset
                // moves the wallet reconciled with the ledger.
                // `binance_history_facts::cash` classifies each row.
                // Get Income History has symbol, incomeType, startTime,
                // endTime (inclusive), limit (max 1000), recvWindow and
                // timestamp; no page cursor.
                let (start, end) = *self.cash_ranges.last().ok_or("history complete")?;
                p.insert("startTime".into(), start.to_string());
                p.insert("endTime".into(), end.to_string());
                p.insert("limit".into(), "1000".into());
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
        let rows = v.as_array().ok_or("missing history records")?;
        if rows.len() > 1000 {
            return Err("history page exceeds requested count".into());
        }
        let mut out = Vec::new();
        let mut max_id = None;
        let mut reached_end = false;
        for row in rows {
            let id = match self.kind {
                Kind::Cash => format!(
                    "{}:{}",
                    row["incomeType"].as_str().ok_or("missing cash type")?,
                    row["tranId"].as_u64().ok_or("missing cash id")?
                ),
                Kind::Orders | Kind::Fills => {
                    let numeric = if matches!(self.kind, Kind::Orders) {
                        row["orderId"].as_u64()
                    } else {
                        row["id"].as_u64()
                    }
                    .ok_or("missing history id")?;
                    if self.next_id.is_some_and(|n| numeric < n) {
                        return Err("regressed history id".into());
                    }
                    max_id = Some(max_id.map_or(numeric, |old: u64| old.max(numeric)));
                    numeric.to_string()
                }
            };
            {
                let t = row["time"].as_u64().ok_or("missing history time")?;
                if matches!(self.kind, Kind::Cash) {
                    let (start, end) = *self.cash_ranges.last().ok_or("history complete")?;
                    if t < start || t > end {
                        return Err("history outside requested range".into());
                    }
                }
                if t >= self.before_ms {
                    reached_end = true;
                    continue;
                }
                // allOrders may return an older order updated inside this
                // window, so validate the latest timestamp as well.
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
        match self.kind {
            Kind::Cash => {
                // Fewer rows than `limit`: this range is complete. A full
                // page proves nothing about the rest of the range (the page
                // documents no row order), so read both halves of it again;
                // rows already seen are deduplicated by `seen`.
                let (start, end) = next.cash_ranges.pop().ok_or("history complete")?;
                if rows.len() >= 1000 {
                    if start == end {
                        return Err(
                            "1000 or more income rows in one millisecond; cannot page".into()
                        );
                    }
                    let middle = start + (end - start) / 2;
                    next.cash_ranges.push((middle + 1, end));
                    next.cash_ranges.push((start, middle));
                }
                next.complete = next.cash_ranges.is_empty();
            }
            Kind::Fills | Kind::Orders => {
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
        // Binance income progresses by narrowing its range, not by new rows.
        let narrowing = matches!(self.kind, Kind::Cash);
        if !next.complete && out.is_empty() && !narrowing {
            return Err("history pagination made no progress".into());
        }
        next.pages += 1;
        next.evidence_hashes.push(hash(&response.body));
        *self = next;
        Ok(out)
    }
}
