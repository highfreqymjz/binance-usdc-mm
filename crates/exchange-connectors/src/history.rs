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
pub fn retention_floor(venue: Venue, now_ms: u64) -> u64 {
    let _ = venue;
    now_ms.saturating_sub(BINANCE_RETENTION_MS)
}

/// Split [since, before) into contiguous ranges each accepted by `Pager::new`.
pub fn windows(venue: Venue, since_ms: u64, before_ms: u64) -> Result<Vec<(u64, u64)>> {
    if since_ms >= before_ms {
        return Err("invalid bounded history interval".into());
    }
    let _ = venue;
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
                // `history_facts::cash` classifies each row.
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
            windows(Venue::Binance, 10, 10 + 5 * w).unwrap(),
            (0..5)
                .map(|i| (10 + i * w, 10 + (i + 1) * w))
                .collect::<Vec<_>>()
        );
        assert!(windows(Venue::Binance, 10, 10).is_err());
        assert_eq!(retention_floor(Venue::Binance, 5), 0);
        assert_eq!(retention_floor(Venue::Binance, 5), 0);
    }

    fn binance_binding() -> Binding {
        let v: Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        serde_json::from_value(v["binding"].clone()).unwrap()
    }

    fn page(rows: Value) -> Response {
        Response {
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

    fn income(kind: &str, id: u64, time: u64) -> Value {
        serde_json::json!({"symbol": "", "incomeType": kind, "income": "1",
            "asset": "USDC", "info": "", "time": time, "tranId": id, "tradeId": ""})
    }

    /// Get Income History lists symbol, incomeType, startTime, endTime
    /// (both inclusive, ms), limit (default 100, max 1000), recvWindow and
    /// timestamp; it has no `page` parameter.
    /// <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Get-Income-History>
    #[test]
    fn binance_income_sends_only_documented_parameters_and_bisects_full_pages() {
        let b = binance_binding();
        let since = 1_000_000;
        let mut pager = Pager::new(b, Kind::Cash, since, since + 1000, 10).unwrap();
        let first = pager.request().unwrap();
        assert_eq!(
            first.parameters,
            BTreeMap::from([
                ("endTime".to_owned(), (since + 999).to_string()),
                ("limit".to_owned(), "1000".to_owned()),
                ("startTime".to_owned(), since.to_string()),
            ])
        );
        // A full page says nothing about the rest of the range, whatever
        // order the venue returns rows in: split the range and read both
        // halves, keeping the rows already seen.
        let full: Vec<Value> = (0..1000)
            .map(|i| income("COMMISSION", i, since + 400 + (i % 10)))
            .collect();
        assert_eq!(pager.accept(&page(Value::Array(full))).unwrap().len(), 1000);
        assert!(!pager.complete);
        let range = |w: &WireRequest| {
            (
                w.parameters["startTime"].parse::<u64>().unwrap(),
                w.parameters["endTime"].parse::<u64>().unwrap(),
            )
        };
        let left = pager.request().unwrap();
        assert_eq!(range(&left), (since, since + 499));
        assert!(!left.parameters.contains_key("page"));
        // Rows outside the range asked for are refused.
        let mut stray = pager.clone();
        assert!(
            stray
                .accept(&page(serde_json::json!([income(
                    "FUNDING_FEE",
                    5000,
                    since + 600
                )])))
                .is_err()
        );
        let rows = pager
            .accept(&page(serde_json::json!([income(
                "FUNDING_FEE",
                1,
                since + 3
            )])))
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(!pager.complete);
        let right = pager.request().unwrap();
        assert_eq!(range(&right), (since + 500, since + 999));
        assert!(
            pager
                .accept(&page(serde_json::json!([])))
                .unwrap()
                .is_empty()
        );
        assert!(pager.complete);
        assert!(pager.request().is_err());

        // A millisecond holding a full page cannot be split: stop, do not guess.
        let mut pager = Pager::new(binance_binding(), Kind::Cash, since, since + 1, 10).unwrap();
        let full: Vec<Value> = (0..1000).map(|i| income("COMMISSION", i, since)).collect();
        assert!(pager.accept(&page(Value::Array(full))).is_err());
    }

    fn json_order(symbol: &str, id: u64, time: u64, update: u64) -> Value {
        serde_json::json!({"symbol": symbol, "orderId": id, "time": time, "updateTime": update})
    }
}
