//! Canonical public observations. Only Depth mutates Book; other channels never
//! manufacture matching-engine order or delete liquidity a second time.
use binance_protocol::{
    Result,
    market::{AggTrade, Exact, Mark, PublicEvent, Ticker},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Depth,
    Accepted,
    Duplicate,
    OldUnverified,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicFacts {
    pub trades: BTreeMap<u64, AggTrade>,
    pub ticker: Option<Ticker>,
    pub mark: Option<Mark>,
    pub accepted_trades: u64,
    pub missing_normal_quantity: u64,
    pub old_unverified: u64,
    pub total_quantity: Exact,
    pub identified_normal_quantity: Exact,
    pub maximum_trade_id: Option<u64>,
    /// This diagnoses incomplete observed IDs, not an asserted exchange sequence contract.
    pub observed_id_discontinuities: u64,
    pub event_time_regressions: u64,
    pub capacity: usize,
    latest_event_times: BTreeMap<String, u64>,
}
impl PublicFacts {
    pub fn new(capacity: usize) -> Result<Self> {
        if capacity == 0 {
            return Err("zero public deduplication capacity".into());
        }
        Ok(Self {
            trades: BTreeMap::new(),
            ticker: None,
            mark: None,
            accepted_trades: 0,
            missing_normal_quantity: 0,
            old_unverified: 0,
            total_quantity: Exact { atoms: 0, scale: 0 },
            identified_normal_quantity: Exact { atoms: 0, scale: 0 },
            maximum_trade_id: None,
            observed_id_discontinuities: 0,
            event_time_regressions: 0,
            capacity,
            latest_event_times: BTreeMap::new(),
        })
    }
    pub fn observe(&mut self, event: &PublicEvent) -> Result<Disposition> {
        let (channel, time) = match event {
            PublicEvent::Depth(d) => ("depth", d.event_ms),
            PublicEvent::Trade(t) => ("trade", t.event_ms),
            PublicEvent::Ticker(t) => ("ticker", t.event_ms),
            PublicEvent::Mark(m) => ("mark", m.event_ms),
        };
        let regressions = self
            .event_time_regressions
            .checked_add(u64::from(
                self.latest_event_times
                    .get(channel)
                    .is_some_and(|old| time < *old),
            ))
            .ok_or("diagnostic overflow")?;
        // Compute all fallible values before any commit; work is O(log cache),
        // with no whole-cache or whole-book copy on a depth/trade message.
        let disposition = match event {
            PublicEvent::Depth(_) => Disposition::Depth,
            PublicEvent::Trade(t) => {
                if let Some(old) = self.trades.get(&t.id) {
                    if old != t {
                        return Err("conflicting aggregate trade identity".into());
                    }
                    Disposition::Duplicate
                } else if self.maximum_trade_id.is_some_and(|old| t.id < old) {
                    self.old_unverified = self
                        .old_unverified
                        .checked_add(1)
                        .ok_or("diagnostic overflow")?;
                    Disposition::OldUnverified
                } else {
                    let total = self.total_quantity.checked_add(t.total_quantity)?;
                    let normal = match t.normal_quantity {
                        Some(q) => self.identified_normal_quantity.checked_add(q)?,
                        None => self.identified_normal_quantity,
                    };
                    let missing = self
                        .missing_normal_quantity
                        .checked_add(u64::from(t.normal_quantity.is_none()))
                        .ok_or("diagnostic overflow")?;
                    let accepted = self
                        .accepted_trades
                        .checked_add(1)
                        .ok_or("counter overflow")?;
                    let gaps = self
                        .observed_id_discontinuities
                        .checked_add(u64::from(
                            self.maximum_trade_id
                                .is_some_and(|old| old.checked_add(1) != Some(t.id)),
                        ))
                        .ok_or("diagnostic overflow")?;
                    self.total_quantity = total;
                    self.identified_normal_quantity = normal;
                    self.missing_normal_quantity = missing;
                    self.accepted_trades = accepted;
                    self.observed_id_discontinuities = gaps;
                    self.maximum_trade_id = Some(t.id);
                    self.trades.insert(t.id, t.clone());
                    if self.trades.len() > self.capacity {
                        self.trades.pop_first();
                    }
                    Disposition::Accepted
                }
            }
            PublicEvent::Ticker(t) => {
                if let Some(old) = &self.ticker {
                    if t.update_id < old.update_id {
                        Disposition::OldUnverified
                    } else if t.update_id == old.update_id {
                        if old != t {
                            return Err("conflicting ticker update identity".into());
                        }
                        Disposition::Duplicate
                    } else {
                        self.ticker = Some(t.clone());
                        Disposition::Accepted
                    }
                } else {
                    self.ticker = Some(t.clone());
                    Disposition::Accepted
                }
            }
            PublicEvent::Mark(m) => {
                self.mark = Some(m.clone());
                Disposition::Accepted
            }
        };
        self.latest_event_times.insert(channel.into(), time);
        self.event_time_regressions = regressions;
        Ok(disposition)
    }
    pub fn ticker_ahead_of(&self, book: &crate::book::Book) -> bool {
        self.ticker
            .as_ref()
            .is_some_and(|t| t.update_id > book.last)
    }
    pub fn digest(&self, book: &crate::book::Book) -> Result<String> {
        use sha2::{Digest, Sha256};
        Ok(format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(book, self)).map_err(|e| e.to_string())?)
        ))
    }
}
