//! Bounded history pagination. Preserve page proofs and reject stalled cursors;
//! completion describes only the requested retained range, never all-time history.
use crate::{
    Result,
    execution::{Binding, WireRequest},
    hash,
    rest::Response,
};
use mm_core::facts::{FundingHistory, FundingRateRange, FundingSettlementObservation};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
#[derive(Debug, Clone, Copy, Serialize, Deserialize, clap::ValueEnum)]
pub enum Kind {
    Fills,
    Cash,
    Orders,
}

/// Pagination proof for public `GET /fapi/v1/fundingRate` observations.
/// These rows describe exchange funding rates and settlement times. They are
/// calibration evidence only and must never be booked as account cash.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FundingPager {
    pub symbol: String,
    pub since_ms: u64,
    pub before_ms: u64,
    pub maximum_pages: usize,
    pub pages: usize,
    pub complete: bool,
    pub evidence_hashes: Vec<String>,
    next_start_ms: u64,
    /// Identities at `next_start_ms`, the only rows that can overlap the
    /// following inclusive page. Retaining the whole interval would make a
    /// bounded page cursor consume memory in proportion to history length.
    boundary: BTreeMap<(u64, String), String>,
    regular: Option<FundingRateRange>,
    special: Option<FundingRateRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_regular: Option<FundingSettlementObservation>,
}

impl FundingPager {
    pub fn new(
        symbol: String,
        since_ms: u64,
        before_ms: u64,
        maximum_pages: usize,
    ) -> Result<Self> {
        crate::validate_symbol(&symbol)?;
        if since_ms > before_ms || maximum_pages == 0 {
            return Err("invalid funding history interval".into());
        }
        Ok(Self {
            symbol,
            since_ms,
            before_ms,
            maximum_pages,
            pages: 0,
            complete: false,
            evidence_hashes: vec![],
            next_start_ms: since_ms,
            boundary: BTreeMap::new(),
            regular: None,
            special: None,
            latest_regular: None,
        })
    }

    pub fn history(&self) -> FundingHistory {
        FundingHistory {
            adjusted_interval_ms: None,
            adjusted_rate_bounds: None,
            since_ms: self.since_ms,
            requested_end_ms: self.before_ms,
            complete: self.complete,
            regular: self.regular.clone(),
            special: self.special.clone(),
            latest_regular: self.latest_regular,
        }
    }

    pub fn request(&self) -> Result<WireRequest> {
        if self.complete || self.pages >= self.maximum_pages {
            return Err("funding history complete or page budget exhausted".into());
        }
        let mut parameters = BTreeMap::new();
        parameters.insert("symbol".into(), self.symbol.clone());
        parameters.insert("startTime".into(), self.next_start_ms.to_string());
        parameters.insert("endTime".into(), self.before_ms.to_string());
        parameters.insert("limit".into(), HISTORY_PAGE_ROWS.to_string());
        Ok(WireRequest {
            method: "GET".into(),
            path: "/fapi/v1/fundingRate".into(),
            parameters,
        })
    }

    /// Accept one ascending Binance page. A full page advances from the last
    /// fundingTime with inclusive overlap, so same-time records are deduped.
    /// If the API cannot prove further progress, the pager refuses completion.
    pub fn accept(&mut self, response: &Response) -> Result<Vec<Value>> {
        self.request()?;
        if !response.complete || response.status != 200 {
            return Err("incomplete/rejected funding history response".into());
        }
        let value: Value =
            serde_json::from_slice(&response.body).map_err(|_| "invalid funding history JSON")?;
        let rows = value.as_array().ok_or("missing funding history records")?;
        if rows.len() > HISTORY_PAGE_ROWS {
            return Err("funding history page exceeds requested count".into());
        }

        let mut next = self.clone();
        let mut output = Vec::new();
        let mut page_identities = BTreeMap::new();
        let mut previous_time = None;
        let mut last_time = None;
        for row in rows {
            if row["symbol"].as_str() != Some(self.symbol.as_str()) {
                return Err("foreign funding history symbol".into());
            }
            let funding_time = row["fundingTime"].as_u64().ok_or("missing fundingTime")?;
            if funding_time < self.next_start_ms || funding_time > self.before_ms {
                return Err("funding history outside requested range".into());
            }
            if previous_time.is_some_and(|previous| funding_time < previous) {
                return Err("funding history is not ascending".into());
            }
            previous_time = Some(funding_time);
            last_time = Some(funding_time);
            let rate_type = row["rateType"].as_str().ok_or("missing funding rateType")?;
            if !matches!(rate_type, "Regular" | "Special") {
                return Err("unsupported funding rateType".into());
            }
            let funding_rate = row["fundingRate"].as_str().ok_or("missing fundingRate")?;
            let rate_atoms = mm_core::wide_atoms(funding_rate, mm_core::facts::SETTLED_FUNDING_RATE_SCALE)?;
            let mark_price = row["markPrice"].as_str().ok_or("missing funding markPrice")?;
            let settlement_mark = mm_core::wide_atoms(mark_price, 18)?;
            if settlement_mark <= 0 {
                return Err("invalid funding markPrice".into());
            }
            let identity = (funding_time, rate_type.to_owned());
            let digest = hash(
                serde_json::to_string(row)
                    .map_err(|error| error.to_string())?
                    .as_bytes(),
            );
            if let Some(previous) = page_identities.get(&identity) {
                if previous != &digest {
                    return Err("conflicting funding history identity".into());
                }
                continue;
            }
            if funding_time == self.next_start_ms
                && let Some(previous) = self.boundary.get(&identity)
            {
                if previous != &digest {
                    return Err("conflicting funding history identity".into());
                }
                page_identities.insert(identity, digest);
                continue;
            }
            page_identities.insert(identity, digest);
            let range = if rate_type == "Regular" {
                next.latest_regular = Some(FundingSettlementObservation {
                    settlement_ms: funding_time, rate_atoms, mark_price_18: Some(settlement_mark),
                });
                &mut next.regular
            } else {
                &mut next.special
            };
            match range {
                Some(range) => {
                    range.settlements = range.settlements.checked_add(1).ok_or("funding count overflow")?;
                    range.minimum_rate_atoms = range.minimum_rate_atoms.min(rate_atoms);
                    range.maximum_rate_atoms = range.maximum_rate_atoms.max(rate_atoms);
                }
                None => *range = Some(FundingRateRange {
                    settlements: 1,
                    minimum_rate_atoms: rate_atoms,
                    maximum_rate_atoms: rate_atoms,
                }),
            }
            output.push(row.clone());
        }

        next.pages += 1;
        next.evidence_hashes.push(response.body_sha256());
        if rows.len() < HISTORY_PAGE_ROWS || last_time.is_some_and(|time| time >= self.before_ms) {
            next.complete = true;
        } else {
            let last_time = last_time.ok_or("full funding page has no rows")?;
            if last_time <= self.next_start_ms {
                return Err("funding history pagination made no progress".into());
            }
            next.next_start_ms = last_time;
            next.boundary = page_identities
                .into_iter()
                .filter(|((funding_time, _), _)| *funding_time == last_time)
                .collect();
        }
        *self = next;
        Ok(output)
    }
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
                p.insert("limit".into(), HISTORY_PAGE_ROWS.to_string());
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
                p.insert("limit".into(), HISTORY_PAGE_ROWS.to_string());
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
                p.insert("limit".into(), HISTORY_PAGE_ROWS.to_string());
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
        if rows.len() > HISTORY_PAGE_ROWS {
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
                if rows.len() >= HISTORY_PAGE_ROWS {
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
                next.complete = rows.len() < HISTORY_PAGE_ROWS || reached_end;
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
        next.evidence_hashes.push(response.body_sha256());
        *self = next;
        Ok(out)
    }
}

#[cfg(test)]
mod funding_tests {
    use super::FundingPager;
    use crate::rest::Response;
    use std::collections::BTreeMap;

    fn response(body: &str) -> Response {
        Response {
            complete: true,
            status: 200,
            body: body.as_bytes().to_vec(),
            retry_after_seconds: None,
            counters: BTreeMap::new(),
            derived: None,
        }
    }

    #[test]
    fn funding_pager_uses_bounded_inclusive_query_and_completes_short_page() {
        let mut pager = FundingPager::new("BTCUSDC".into(), 100, 200, 2).unwrap();
        let request = pager.request().unwrap();
        assert_eq!(request.path, "/fapi/v1/fundingRate");
        assert_eq!(request.parameters["startTime"], "100");
        assert_eq!(request.parameters["endTime"], "200");
        assert_eq!(request.parameters["limit"], "1000");

        let rows = pager
            .accept(&response(
                r#"[{"symbol":"BTCUSDC","fundingTime":100,"fundingRate":"0.0001","markPrice":"50000.0","rateType":"Regular"}]"#,
            ))
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert!(pager.complete);
        assert_eq!(pager.evidence_hashes.len(), 1);
    }

    #[test]
    fn funding_pager_overlaps_the_boundary_and_deduplicates_by_rate_identity() {
        let mut pager = FundingPager::new("BTCUSDC".into(), 100, 1200, 2).unwrap();
        let first_page = serde_json::Value::Array(
            (100..1100)
                .map(|funding_time| {
                    serde_json::json!({
                        "symbol": "BTCUSDC",
                        "fundingTime": funding_time,
                        "fundingRate": "0.0001",
                        "markPrice": "50000.0",
                        "rateType": "Regular"
                    })
                })
                .collect(),
        );
        let first_body = serde_json::to_string(&first_page).unwrap();
        assert_eq!(pager.accept(&response(&first_body)).unwrap().len(), 1000);
        assert!(!pager.complete);
        assert_eq!(pager.request().unwrap().parameters["startTime"], "1099");

        let second = response(
            r#"[{"symbol":"BTCUSDC","fundingTime":1099,"fundingRate":"0.0001","markPrice":"50000.0","rateType":"Regular"},{"symbol":"BTCUSDC","fundingTime":1200,"fundingRate":"0.0002","markPrice":"50000.0","rateType":"Regular"}]"#,
        );
        let rows = pager.accept(&second).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["fundingTime"], 1200);
        assert!(pager.complete);
        assert_eq!(pager.evidence_hashes.len(), 2);
    }

    #[test]
    fn funding_pager_rejects_conflicting_identity_without_advancing() {
        let mut pager = FundingPager::new("BTCUSDC".into(), 100, 200, 2).unwrap();
        pager
            .accept(&response(
                r#"[{"symbol":"BTCUSDC","fundingTime":100,"fundingRate":"0.0001","markPrice":"50000.0","rateType":"Regular"}]"#,
            ))
            .unwrap();
        let conflict = response(
            r#"[{"symbol":"BTCUSDC","fundingTime":100,"fundingRate":"0.0002","markPrice":"50000.0","rateType":"Regular"}]"#,
        );
        assert!(pager.accept(&conflict).is_err());
        assert_eq!(pager.pages, 1);
    }

    #[test]
    fn funding_pager_rejects_unknown_rate_type_without_advancing() {
        let mut pager = FundingPager::new("BTCUSDC".into(), 100, 200, 2).unwrap();
        let unknown_type = response(
            r#"[{"symbol":"BTCUSDC","fundingTime":100,"fundingRate":"0.0001","markPrice":"50000.0","rateType":"NORMAL"}]"#,
        );
        assert!(pager.accept(&unknown_type).is_err());
        assert_eq!(pager.pages, 0);
        assert!(pager.evidence_hashes.is_empty());
    }

    #[test]
    fn funding_rate_type_is_part_of_the_identity_at_the_same_settlement_time() {
        let mut pager = FundingPager::new("BTCUSDC".into(), 100, 200, 2).unwrap();
        let rows = pager
            .accept(&response(
                r#"[{"symbol":"BTCUSDC","fundingTime":100,"fundingRate":"0.0001","markPrice":"50000.0","rateType":"Regular"},{"symbol":"BTCUSDC","fundingTime":100,"fundingRate":"-0.0002","markPrice":"50000.0","rateType":"Special"}]"#,
            ))
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(pager.complete);
    }
}

/// Maximum rows requested and accepted per Binance history response.
pub(crate) const HISTORY_PAGE_ROWS: usize = 1_000;
