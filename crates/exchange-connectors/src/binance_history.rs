//! Bounded history pagination. Preserve page proofs and reject stalled cursors;
//! completion describes only the requested retained range, never all-time history.
use crate::{
    Result,
    execution::{Binding, WireRequest},
    json_hash,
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
    pub pages: usize,
    pub complete: bool,
    pub evidence_hashes: Vec<String>,
    next_start_ms: u64,
    /// Identities at `next_start_ms`, the only rows that can overlap the
    /// following inclusive page. Retaining the whole interval would make a
    /// bounded page cursor consume memory in proportion to history length.
    boundary: BTreeMap<String, String>,
    regular: Option<FundingRateRange>,
    special: Option<FundingRateRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest_regular: Option<FundingSettlementObservation>,
}

impl FundingPager {
    /// Query at least one venue-reported interval, including the left
    /// boundary. Keep the previous regular anchor across a change of cadence.
    /// This selects evidence only. No synthetic settlement or assumed cadence.
    pub(crate) fn for_reconciliation(
        symbol: String,
        account_since: u64,
        end: u64,
        interval: Option<u64>,
        previous: Option<&FundingHistory>,
    ) -> Result<Self> {
        if account_since > end || interval == Some(0) {
            return Err("invalid funding recovery bounds".into());
        }
        let previous = previous.filter(|h| h.complete && h.requested_end_ms <= end)
            .and_then(|h| h.latest_regular)
            .map(|s| s.settlement_ms)
            .filter(|&t| t >= binance_retention_floor(end));
        let start = account_since.min(end.saturating_sub(interval.unwrap_or(0)))
            .min(previous.unwrap_or(account_since));
        Self::new(symbol, start, end)
    }

    pub fn new(
        symbol: String,
        since_ms: u64,
        before_ms: u64,
    ) -> Result<Self> {
        crate::validate_symbol(&symbol)?;
        if since_ms > before_ms {
            return Err("invalid funding history interval".into());
        }
        Ok(Self {
            symbol,
            since_ms,
            before_ms,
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
        if self.complete {
            return Err("funding history complete".into());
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
    pub fn accept(&mut self, response: &Response) -> Result<()> {
        if self.complete { return Err("funding history complete".into()); }
        if !response.complete || response.status != 200 {
            return Err("incomplete/rejected funding history response".into());
        }
        let value = response.json("invalid funding history JSON")?;
        let rows = value.as_array().ok_or("missing funding history records")?;
        if rows.len() > HISTORY_PAGE_ROWS {
            return Err("funding history page exceeds requested count".into());
        }

        let mut regular = self.regular.clone();
        let mut special = self.special.clone();
        let mut latest_regular = self.latest_regular;
        let mut page_identities = BTreeMap::new();
        let mut overlap = 0usize;
        let mut last_time = None;
        for row in rows {
            if row["symbol"].as_str() != Some(self.symbol.as_str()) {
                return Err("foreign funding history symbol".into());
            }
            let funding_time = row["fundingTime"].as_u64().ok_or("missing fundingTime")?;
            if funding_time < self.next_start_ms || funding_time > self.before_ms {
                return Err("funding history outside requested range".into());
            }
            if last_time.is_some_and(|previous| funding_time < previous) {
                return Err("funding history is not ascending".into());
            }
            // The page is ascending. Only the current timestamp can repeat,
            // and the persisted boundary time is already next_start_ms.
            if last_time != Some(funding_time) {
                page_identities.clear();
            }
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
            let digest = json_hash(row)?;
            if let Some(previous) = page_identities.get(rate_type) {
                if previous != &digest {
                    return Err("conflicting funding history identity".into());
                }
                continue;
            }
            if funding_time == self.next_start_ms
                && let Some(previous) = self.boundary.get(rate_type)
            {
                if previous != &digest {
                    return Err("conflicting funding history identity".into());
                }
                overlap += 1;
                page_identities.insert(rate_type.to_owned(), digest);
                continue;
            }
            page_identities.insert(rate_type.to_owned(), digest);
            let range = if rate_type == "Regular" {
                latest_regular = Some(FundingSettlementObservation {
                    settlement_ms: funding_time, rate_atoms, mark_price_18: Some(settlement_mark),
                });
                &mut regular
            } else {
                &mut special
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
        }

        // An empty or shifted response cannot prove an inclusive overlap.
        if overlap != self.boundary.len() {
            return Err("funding history missing previous page boundary".into());
        }
        let pages = self.pages.checked_add(1).ok_or("funding page count overflow")?;
        // Commit only after proving inclusive overlap and forward progress.
        if rows.len() < HISTORY_PAGE_ROWS {
            self.complete = true;
            self.boundary.clear();
        } else {
            let last_time = last_time.ok_or("full funding page has no rows")?;
            if last_time <= self.next_start_ms {
                return Err("funding history pagination made no progress".into());
            }
            self.next_start_ms = last_time;
            self.boundary = page_identities;
        }
        self.pages = pages;
        self.evidence_hashes.push(response.body_sha256());
        self.latest_regular = latest_regular;
        self.regular = regular;
        self.special = special;
        Ok(())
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
    ) -> Result<Self> {
        binding.validate()?;
        if since_ms >= before_ms {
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
            pages: 0,
            complete: false,
            evidence_hashes: vec![],
            next_id: None,
            cash_ranges: vec![(since_ms, before_ms - 1)],
            seen: BTreeMap::new(),
        })
    }
    pub fn request(&self) -> Result<WireRequest> {
        if self.complete {
            return Err("history complete".into());
        }
        let mut p = BTreeMap::new();
        let path = match self.kind {
            Kind::Fills | Kind::Orders => {
                let (path, cursor) = if matches!(self.kind, Kind::Fills) {
                    ("/fapi/v1/userTrades", "fromId")
                } else {
                    ("/fapi/v1/allOrders", "orderId")
                };
                p.insert("symbol".into(), self.binding.contract.identity.instrument.clone());
                p.insert("limit".into(), HISTORY_PAGE_ROWS.to_string());
                if let Some(id) = self.next_id {
                    p.insert(cursor.into(), id.to_string());
                } else {
                    p.insert("startTime".into(), self.since_ms.to_string());
                    p.insert("endTime".into(), (self.before_ms - 1).to_string());
                }
                path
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
        if self.complete { return Err("history complete".into()); }
        if !response.complete || response.status != 200 {
            return Err("incomplete/rejected history response".into());
        }
        let v = response.json("invalid history JSON")?;
        // Stage this page only. A conflict must leave all previous evidence intact.
        let mut additions = BTreeMap::new();
        let mut cash_ranges = self.cash_ranges.clone();
        let mut next_id = self.next_id;
        let complete;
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
                    // Reject foreign rows before they can advance the ID
                    // cursor or certify the end of this symbol's history.
                    if row["symbol"].as_str() != Some(self.binding.contract.identity.instrument.as_str()) {
                        return Err("foreign history symbol".into());
                    }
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
            let digest = json_hash(row)?;
            if let Some(old) = additions.get(&id).or_else(|| self.seen.get(&id)) {
                if old != &digest {
                    return Err("conflicting historical identity".into());
                }
            } else {
                additions.insert(id, digest);
                out.push(row.clone());
            }
        }
        match self.kind {
            Kind::Cash => {
                // Fewer rows than `limit`: this range is complete. A full
                // page proves nothing about the rest of the range (the page
                // documents no row order), so read both halves of it again;
                // rows already seen are deduplicated by `seen`.
                let (start, end) = cash_ranges.pop().ok_or("history complete")?;
                if rows.len() >= HISTORY_PAGE_ROWS {
                    if start == end {
                        return Err(
                            "1000 or more income rows in one millisecond; cannot page".into()
                        );
                    }
                    let middle = start + (end - start) / 2;
                    cash_ranges.push((middle + 1, end));
                    cash_ranges.push((start, middle));
                }
                complete = cash_ranges.is_empty();
            }
            Kind::Fills | Kind::Orders => {
                complete = rows.len() < HISTORY_PAGE_ROWS || reached_end;
                if !complete {
                    next_id = Some(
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
        if !complete && out.is_empty() && !narrowing {
            return Err("history pagination made no progress".into());
        }
        let pages = self.pages.checked_add(1).ok_or("history page count overflow")?;
        self.seen.extend(additions);
        self.cash_ranges = cash_ranges;
        self.next_id = next_id;
        self.complete = complete;
        self.pages = pages;
        self.evidence_hashes.push(response.body_sha256());
        Ok(out)
    }
}

/// Maximum rows requested and accepted per Binance history response.
pub(crate) const HISTORY_PAGE_ROWS: usize = 1_000;

#[test]
fn public_funding_anchor_survives_a_short_private_reconciliation() {
    let period = 8 * 3_600_000;
    let end = 2 * period;
    let recent = end - 300_000;
    let mut pager = FundingPager::for_reconciliation("SOLUSDC".into(), recent, end,
        Some(period), None).unwrap();
    let wire = pager.request().unwrap();
    assert_eq!(wire.parameters["startTime"], period.to_string());
    assert_eq!(wire.parameters["endTime"], end.to_string());
    let row = serde_json::json!({"symbol":"SOLUSDC","fundingTime":period,
        "rateType":"Regular","fundingRate":"0.0001","markPrice":"120"});
    pager.accept(&Response {
        complete: true, status: 200, body: serde_json::to_vec(&[row]).unwrap(),
        retry_after_seconds: None, counters: Default::default(), derived: None,
    }).unwrap();
    let history = pager.history();
    assert_eq!(history.following_regular_settlement_ms(end), Some(end + period));
    let next = FundingPager::for_reconciliation("SOLUSDC".into(), recent, end+1,
        None, Some(&history)).unwrap();
    assert_eq!(next.since_ms, period);
    assert_eq!(next.history().latest_regular, None);
    assert_eq!(FundingPager::for_reconciliation("SOLUSDC".into(), 1, end,
        Some(period), None).unwrap().since_ms, 1);
    assert!(FundingPager::for_reconciliation("SOLUSDC".into(), end+1, end,
        Some(period), None).is_err());
}
