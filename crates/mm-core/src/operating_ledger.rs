//! Financial changes derived from one applied Core WAL frame.
mod archive;
use archive::BookingArchive;
use crate::{
    Result,
    engine::{Event, State},
    input::Fact,
};
use serde::{Deserialize, Serialize};
use sha2::Digest;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::io::{Read, Write};

const BLOCK_BATCHES: usize = 32;
const BLOCK_BYTES: u64 = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BookingBlock {
    last: u64,
    bytes: u64,
    sha256: String,
    data: String,
}


#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TradeChange {
    pub trade_id: u64,
    pub order_id: Option<u64>,
    pub newly_booked: bool,
    pub forced_close_reason: Option<String>,
    pub gross_cash_18: i128,
    pub fee_delta_18: i128,
    pub notional_atoms: i128,
    pub maker: Option<bool>,
    pub execution_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CashBooking {
    pub identity: String,
    pub amount_18: i128,
    pub capital: bool,
    pub reported_income_ms: Option<u64>,
}

/// Equity immediately around an isolated booked capital flow, at the
/// same Mark. Both values are in 10^-18 settlement units.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapitalBoundary {
    pub before_18: i128,
    pub after_18: i128,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BookingBatch {
    pub receive_ns: u64,
    pub trades: Vec<TradeChange>,
    pub cash: Vec<CashBooking>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capital_boundary: Option<CapitalBoundary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedDrawdown {
    pub peak_wealth_18: i128,
    pub maximum_drawdown_18: i128,
    pub skipped_cuts: u64,
}

/// A closed operating period, 10^-18 settlement units
/// (`OperatingLedger::reconcile`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeriodReconciliation {
    pub exact_cash_change_18: i128,
    pub recomputed_cash_change_18: i128,
    pub marked_position_change_18: i128,
    pub trading_wealth_change_18: i128,
}

/// Period summaries share the append-only booking archive. Each owns
/// exactly the batches in (opening WAL sequence, closing WAL sequence].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClosedPeriod {
    pub opening: crate::engine::OperatingOpening,
    pub closing: crate::engine::OperatingOpening,
    pub first_unprojected_sequence: Option<u64>,
    capital_atom_ns: i128,
    observed_drawdown: Option<ObservedDrawdown>,
    decisions: usize,
    decisions_with_plan: usize,
    attempts: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingLedger {
    pub(crate) previous: imbl::Vector<std::sync::Arc<ClosedPeriod>>,
    #[serde(default, skip_serializing_if = "BookingArchive::is_empty")]
    sealed_bookings: BookingArchive,
    pub bookings: imbl::OrdMap<u64, BookingBatch>,
    pub first_unprojected_sequence: Option<u64>,
    pub closing: Option<crate::engine::OperatingOpening>,
    pub capital_atom_ns: i128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_drawdown: Option<ObservedDrawdown>,
    pub decisions: usize,
    pub decisions_with_plan: usize,
    pub attempted: imbl::OrdSet<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempted_count: Option<usize>,
}

impl OperatingLedger {
    pub fn first_opening_ns(&self) -> Option<u64> {
        self.previous.front().map(|period| period.opening.completed_ns)
    }

    pub fn last_booking_sequence(&self) -> Option<u64> {
        self.sealed_bookings.last.max(self.bookings.get_max().map(|(&sequence, _)| sequence))
    }

    pub(crate) fn earliest_gap(&self) -> Option<u64> {
        self.previous.iter().find_map(|period| period.first_unprojected_sequence)
            .or(self.first_unprojected_sequence)
    }

    pub(crate) fn reopen(&mut self, opening: crate::engine::OperatingOpening) {
        let attempts = self.attempted_count();
        self.previous.push_back(std::sync::Arc::new(ClosedPeriod {
            opening,
            closing: self.closing.take().expect("reopening a closed period"),
            first_unprojected_sequence: self.first_unprojected_sequence.take(),
            capital_atom_ns: std::mem::take(&mut self.capital_atom_ns),
            observed_drawdown: self.observed_drawdown.take(),
            decisions: std::mem::take(&mut self.decisions),
            decisions_with_plan: std::mem::take(&mut self.decisions_with_plan),
            attempts,
        }));
        self.attempted.clear();
        self.attempted_count = None;
    }

    pub fn attempted_count(&self) -> usize {
        self.attempted_count.unwrap_or(self.attempted.len())
    }

    pub(crate) fn compact_recovered_metrics(&mut self) -> Result<()> {
        self.attempted_count = Some(self.attempted_count());
        self.attempted.clear();
        Ok(())
    }

    // Seal an old prefix. Oversized individual batches stay intact in the hot map.
    // They retain their original WAL sequence and do not change the deduplication ledger.
    fn seal_prefix(&mut self) -> Result<()> {
        if self.bookings.len() < 2 * BLOCK_BATCHES { return Ok(()); }
        let previous = self.sealed_bookings.last;
        let mut rows = Vec::new();
        let mut total = 0usize;
        for (&sequence, batch) in self.bookings.range((previous.map_or(std::ops::Bound::Unbounded, std::ops::Bound::Excluded),
                std::ops::Bound::Unbounded)).take(BLOCK_BATCHES) {
            let count = batch.trades.len().saturating_add(batch.cash.len());
            if count > 256 {
                if rows.is_empty() { continue; }
                break;
            }
            total = total.saturating_add(count);
            if total > 512 { break; }
            rows.push((sequence, batch));
        }
        if rows.is_empty() { return Ok(()); }
        let raw = serde_json::to_vec(&rows).map_err(|e| e.to_string())?;
        if raw.len() as u64 > BLOCK_BYTES { return Ok(()); }
        let mut writer = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        writer.write_all(&raw).map_err(|e| e.to_string())?;
        let data = STANDARD.encode(writer.finish().map_err(|e| e.to_string())?);
        let first = rows[0].0;
        let last = rows[rows.len() - 1].0;
        let keys: Vec<_> = rows.into_iter().map(|(key, _)| key).collect();
        self.sealed_bookings.push(first, &BookingBlock {
            last, bytes: raw.len() as u64, sha256: crate::journal::hex(&sha2::Sha256::digest(&raw)), data,
        })?;
        for key in keys { self.bookings.remove(&key); }
        Ok(())
    }

    /// Read the unobserved WAL suffix. Normally all of it is still hot.
    /// A delayed observer may have missed an entire sealed prefix.
    pub fn visit_bookings_after(
        &self, after: Option<u64>, mut visit: impl FnMut(u64, &BookingBatch),
    ) -> Result<()> {
        use std::ops::Bound;
        if self.sealed_bookings.last.is_some_and(|last| Some(last) > after) {
            return self.visit_all_bookings(|sequence, batch| {
                if Some(sequence) > after { visit(sequence, batch); }
                Ok(())
            });
        }
        for (&sequence, batch) in self.bookings.range((after.map_or(Bound::Unbounded, Bound::Excluded), Bound::Unbounded)) {
            visit(sequence, batch);
        }
        Ok(())
    }

    pub(crate) fn visit_all_bookings(&self, mut visit: impl FnMut(u64, &BookingBatch) -> Result<()>) -> Result<()> {
        let mut hot = self.bookings.iter().peekable();
        let mut prior = None;
        self.sealed_bookings.visit(|first, block| {
            while hot.peek().is_some_and(|(key, _)| **key < first) {
                let (&key, batch) = hot.next().expect("peeked");
                visit(key, batch)?;
            }
            if block.bytes > BLOCK_BYTES || block.data.len() as u64 > BLOCK_BYTES * 2
                || first > block.last || prior.is_some_and(|end| end >= first)
                || hot.peek().is_some_and(|(key, _)| **key <= block.last) {
                return Err("overlapping or oversized financial history block".into());
            }
            let wire = STANDARD.decode(&block.data).map_err(|e| e.to_string())?;
            let mut decoder = flate2::bufread::ZlibDecoder::new(wire.as_slice());
            let mut raw = Vec::new();
            decoder.by_ref().take(block.bytes + 1).read_to_end(&mut raw).map_err(|e| e.to_string())?;
            if raw.len() as u64 != block.bytes || decoder.total_in() != wire.len() as u64
                || crate::journal::hex(&sha2::Sha256::digest(&raw)) != block.sha256 {
                return Err("financial history block content mismatch".into());
            }
            let rows: Vec<(u64, BookingBatch)> = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
            if rows.len() > BLOCK_BATCHES || rows.first().map(|r| r.0) != Some(first)
                || rows.last().map(|r| r.0) != Some(block.last) || rows.windows(2).any(|r| r[0].0 >= r[1].0) {
                return Err("financial history block sequence mismatch".into());
            }
            for (key, batch) in rows { visit(key, &batch)?; }
            prior = Some(block.last);
            Ok(())
        })?;
        for (&key, batch) in hot { visit(key, batch)?; }
        Ok(())
    }

    /// Reports and reconciliation both consume only the current period.
    pub fn visit_bookings(&self, mut visit: impl FnMut(u64, &BookingBatch) -> Result<()>) -> Result<()> {
        let after = self.previous.back().map(|period| {
            period.closing.wal_anchor.as_ref().map(|anchor| anchor.sequence)
                .ok_or("prior operating close lacks its WAL anchor")
        }).transpose()?;
        self.visit_all_bookings(|sequence, batch| {
            if Some(sequence) > after { visit(sequence, batch)?; }
            Ok(())
        })
    }

    /// Reconcile a closed period using only the retained bookings and
    /// boundaries: the exact trading cash change against its recomputation
    /// from the bookings (the synthetic cash ledger), and the trading wealth
    /// change, that cash change plus the change of the position value at the
    /// two cuts' Official Marks.
    pub fn reconcile(&self, opening: &crate::engine::OperatingOpening) -> Result<PeriodReconciliation> {
        let closing = self.closing.as_ref().ok_or("operating close is missing")?;
        if self.first_unprojected_sequence.is_some() {
            return Err("operating ledger has a projection gap".into());
        }
        let exact = closing
            .trading_cash_18
            .checked_sub(opening.trading_cash_18)
            .ok_or("operating cash difference overflow")?;
        let mut recomputed = 0_i128;
        self.visit_bookings(|_, batch| {
            for trade in &batch.trades {
                recomputed = recomputed.checked_add(trade.gross_cash_18)
                    .and_then(|total| total.checked_sub(trade.fee_delta_18)).ok_or("operating trade cash overflow")?;
            }
            for cash in batch.cash.iter().filter(|cash| !cash.capital) {
                recomputed = recomputed.checked_add(cash.amount_18).ok_or("operating cash overflow")?;
            }
            Ok(())
        })?;
        let marked_position_change_18 = closing.marked_position_18
            .checked_sub(opening.marked_position_18)
            .ok_or("operating position value change overflow")?;
        Ok(PeriodReconciliation {
            exact_cash_change_18: exact,
            recomputed_cash_change_18: recomputed,
            marked_position_change_18,
            trading_wealth_change_18: exact.checked_add(marked_position_change_18)
                .ok_or("operating wealth change overflow")?,
        })
    }

    pub(crate) fn record(&mut self, sequence: u64, before: &State, event: &Event, after: &State) {
        self.record_drawdown(before, event, after);
        if self.record_metrics(before, event, after).is_err() {
            self.first_unprojected_sequence.get_or_insert(sequence);
        }
        let collect = || -> Result<BookingBatch> {
            let bookings = FrameBookings::new(before, event, after)?;
            let mut batch = BookingBatch {
                receive_ns: after.clock_ns,
                trades: bookings.trades().collect::<Result<_>>()?,
                cash: bookings.cash().collect::<Result<_>>()?,
                capital_boundary: None,
            };
            if let Some(flow) = batch.capital_flow_18() {
                batch.capital_boundary = capital_boundary(before, after, flow);
            }
            Ok(batch)
        };
        match collect() {
            Ok(batch) if !batch.trades.is_empty() || !batch.cash.is_empty() => {
                self.bookings.insert(sequence, batch);
                if self.bookings.len() % BLOCK_BATCHES == 0 {
                    // Compression is optional. An encoding failure leaves the original prefix intact.
                    let _ = self.seal_prefix();
                }
            }
            Ok(_) => {}
            Err(_) => {
                self.first_unprojected_sequence.get_or_insert(sequence);
            }
        }
    }

    pub(crate) fn start_observed_drawdown(&mut self, opening_wealth_18: i128) {
        self.observed_drawdown = Some(ObservedDrawdown {
            peak_wealth_18: opening_wealth_18,
            maximum_drawdown_18: 0,
            skipped_cuts: 0,
        });
    }

    fn record_drawdown(&mut self, before: &State, event: &Event, after: &State) {
        let Some(drawdown) = &mut self.observed_drawdown else { return };
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            drawdown.skipped_cuts = drawdown.skipped_cuts.saturating_add(1);
            return;
        }
        let mark_cut = |state: &State| state.official_mark.as_ref()
            .map(|mark| (mark.price_atoms, mark.residual, mark.receive_ns));
        if before.ledger == after.ledger
            && before.position_confirmed == after.position_confirmed
            && (after.ledger.position == 0 || mark_cut(before) == mark_cut(after))
        {
            return;
        }
        let Some(value) = after.marked_trading_wealth(after.clock_ns)
            .and_then(|wealth| wealth.trading_wealth_18())
        else {
            drawdown.skipped_cuts = drawdown.skipped_cuts.saturating_add(1);
            return;
        };
        drawdown.peak_wealth_18 = drawdown.peak_wealth_18.max(value);
        let Some(decline) = drawdown.peak_wealth_18.checked_sub(value) else {
            self.observed_drawdown = None;
            return;
        };
        drawdown.maximum_drawdown_18 = drawdown.maximum_drawdown_18.max(decline);
    }

    fn record_metrics(&mut self, before: &State, event: &Event, after: &State) -> Result<()> {
        match event {
            Event::Decision { record, .. } => {
                self.decisions += 1;
                self.decisions_with_plan += usize::from(!record.plan.commands.is_empty());
            }
            Event::Attempt { .. } => {
                // Core admits only Prepared -> Attempted, once per command identity.
                self.attempted_count = Some(self.attempted_count().checked_add(1)
                    .ok_or("operating attempt counter overflow")?);
            }
            _ => {}
        }
        let elapsed_ns = after.clock_ns.checked_sub(before.clock_ns)
            .ok_or("operating capital clock regressed")?;
        if elapsed_ns == 0 {
            return Ok(());
        }
        let position = before.ledger.position.checked_abs().ok_or("position overflow")?;
        let quantity = before.active_orders().try_fold(position, |sum, (_, managed)| {
            sum.checked_add(managed.order.remaining_bound()).ok_or("exposure overflow")
        })?;
        if quantity == 0 {
            return Ok(());
        }
        let mark = before.official_mark.as_ref().ok_or("capital exposure lacks an official mark")?;
        let contract = &before.config.contract;
        // Capital the exposure occupies: its margin. The expected exit cost is
        // valued in V and the safety exit liability is a hard check, neither
        // capital spent.
        let margin = contract.margin_requirement(contract.notional(mark.margin_atoms()?, quantity)?)?;
        self.capital_atom_ns = margin
            .checked_mul(i128::from(elapsed_ns))
            .and_then(|slice| self.capital_atom_ns.checked_add(slice))
            .ok_or("period capital occupancy overflow")?;
        Ok(())
    }
}

impl BookingBatch {
    fn capital_flow_18(&self) -> Option<i128> {
        if self.cash.is_empty() || !self.trades.is_empty() || self.cash.iter().any(|cash| !cash.capital) {
            return None;
        }
        self.cash.iter().try_fold(0_i128, |sum, cash| sum.checked_add(cash.amount_18))
    }
}

fn capital_boundary(before: &State, after: &State, flow: i128) -> Option<CapitalBoundary> {
    let opening = before.marked_trading_wealth(before.clock_ns)?;
    let mark = |state: &State| state.official_mark.as_ref()
        .map(|mark| (mark.receive_ns, mark.exact_atoms().ok()));
    if before.ledger.position != after.ledger.position || after.ledger.missing_fees() != 0
        || (opening.position != 0 && mark(before) != mark(after))
    {
        return None;
    }
    let decimals = before.config.contract.money_decimals;
    let before_18 = before.ledger.exact_cash_ratio(decimals).ok()?.0
        .checked_add(opening.marked_position_18)?;
    let after_18 = after.ledger.exact_cash_ratio(decimals).ok()?.0
        .checked_add(opening.marked_position_18)?;
    (after_18.checked_sub(before_18)? == flow).then_some(CapitalBoundary { before_18, after_18 })
}

/// The caller supplies the before and after states of the same applied frame.
pub struct FrameBookings<'a> {
    before: &'a State,
    after: &'a State,
    event: &'a Event,
    facts: &'a [Fact],
    scale: i128,
}

impl<'a> FrameBookings<'a> {
    pub fn new(before: &'a State, event: &'a Event, after: &'a State) -> Result<Self> {
        let facts = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => &frame.facts[..],
            _ => &[],
        };
        let decimals = after.config.contract.money_decimals;
        if before.config.contract.money_decimals != decimals {
            return Err("money unit changed across booking frame".into());
        }
        let exponent = crate::RESIDUAL_DECIMALS
            .checked_sub(decimals)
            .ok_or("money unit exceeds settlement precision")?;
        Ok(Self {
            before,
            after,
            event,
            facts,
            scale: 10_i128.pow(u32::from(exponent)),
        })
    }

    fn exact(&self, atoms: i128, residual: i128) -> Result<i128> {
        atoms
            .checked_mul(self.scale)
            .and_then(|value| value.checked_add(residual))
            .ok_or_else(|| "booked amount exceeds settlement precision".into())
    }

    pub fn trades(&self) -> impl Iterator<Item = Result<TradeChange>> + '_ {
        self.before
            .ledger
            .trade_changes(&self.after.ledger)
            .map(|(prior, trade)| {
                let prior_fee = prior
                    .map(|old| self.exact(old.fee.unwrap_or(0), old.fee_residual))
                    .transpose()?
                    .unwrap_or(0);
                let fee_delta_18 = self
                    .exact(trade.fee.unwrap_or(0), trade.fee_residual)?
                    .checked_sub(prior_fee)
                    .ok_or("fee delta overflow")?;
                let notional_atoms = self
                    .after
                    .config
                    .contract
                    .notional(trade.price, trade.quantity)?;
                let gross_cash_18 = if prior.is_none() {
                    let signed = notional_atoms
                        .checked_mul(-i128::from(trade.side))
                        .ok_or("signed trade notional overflow")?;
                    self.exact(signed, 0)?
                } else {
                    0
                };
                let order_id = match self.event {
                    Event::Fill {
                        order_id,
                        trade: fill,
                        ..
                    } if fill.id == trade.id => Some(*order_id),
                    _ => self.facts.iter().find_map(|fact| match fact {
                        Fact::Fill {
                            order_id,
                            trade: fill,
                            ..
                        } if fill.id == trade.id => Some(*order_id),
                        _ => None,
                    }),
                };
                Ok(TradeChange {
                    trade_id: trade.id,
                    order_id,
                    newly_booked: prior.is_none(),
                    forced_close_reason: trade.forced_close_reason.clone(),
                    gross_cash_18,
                    fee_delta_18,
                    notional_atoms,
                    maker: trade.maker,
                    execution_ms: trade.execution_ms,
                })
            })
    }

    pub fn cash(&self) -> impl Iterator<Item = Result<CashBooking>> + '_ {
        self.before
            .ledger
            .new_cash_ids(&self.after.ledger)
            .map(|id| {
                let (delta, residual, capital) = self
                    .after
                    .ledger
                    .recorded_cash(id)
                    .ok_or("booked cash identity missing")?;
                let reported_income_ms = self.facts.iter().find_map(|fact| match fact {
                    Fact::Cash {
                        id: fact_id,
                        reported_income_ms,
                        ..
                    } if fact_id == id => *reported_income_ms,
                    _ => None,
                });
                Ok(CashBooking {
                    identity: id.to_owned(),
                    amount_18: self.exact(delta, residual)?,
                    capital,
                    reported_income_ms,
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{OperatingOpening, OperatingWalAnchor, VenueReconciliation};

    #[test]
    fn retained_bookings_reconcile_without_market_history() -> Result<()> {
        let boundary = |sequence, cash| OperatingOpening {
            reconciliation_sha256: "reconciliation".into(),
            completed_ns: sequence,
            trading_cash_18: cash,
            position: 0,
            mark: None,
            marked_position_18: 0,
            venue: VenueReconciliation { ledger_cash_18: cash, venue_cash_18: cash, cash_tolerance_18: 0, equity: None },
            wal_anchor: Some(OperatingWalAnchor {
                sequence,
                chain_sha256: "00".repeat(32),
            }),
        };
        let opening = boundary(2, 100);
        let mut projection = OperatingLedger {
            closing: Some(boundary(5, 112)),
            ..OperatingLedger::default()
        };
        projection.bookings.insert(
            3,
            BookingBatch {
                receive_ns: 3,
                capital_boundary: None,
                trades: vec![TradeChange {
                    trade_id: 7,
                    order_id: Some(8),
                    newly_booked: true,
                    forced_close_reason: None,
                    gross_cash_18: 15,
                    fee_delta_18: 2,
                    notional_atoms: 15,
                    maker: Some(true),
                    execution_ms: Some(1),
                }],
                cash: vec![
                    CashBooking {
                        identity: "funding".into(),
                        amount_18: -1,
                        capital: false,
                        reported_income_ms: Some(1),
                    },
                    CashBooking {
                        identity: "transfer".into(),
                        amount_18: 1000,
                        capital: true,
                        reported_income_ms: None,
                    },
                ],
            },
        );
        let encoded = serde_json::to_vec(&projection).map_err(|error| error.to_string())?;
        let mut restored: OperatingLedger =
            serde_json::from_slice(&encoded).map_err(|error| error.to_string())?;
        let period = restored.reconcile(&opening)?;
        assert_eq!((period.exact_cash_change_18, period.recomputed_cash_change_18), (12, 12));
        assert_eq!(period.trading_wealth_change_18, 12);
        restored.first_unprojected_sequence = Some(4);
        assert!(restored.reconcile(&opening).is_err());
        Ok(())
    }
}

/// Optional frozen scheduling evidence from an account-scoped operating report.
/// Uses the fixed checkpoint deadline, never establishes economic eligibility.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeProgress {
    pub venue: String,
    pub account: String,
    pub instrument: String,
    pub currency: String,
    pub closing_chain_sha256: String,
    pub as_of_ns: u64,
    pub target_ns: u64,
    pub fx_until_ns: u64,
    pub usd_nanos_per_unit: i128,
    pub gross_execution_atoms: i128,
    pub retained_atom_usd_nanos: i128,
    pub money_decimals: u8,
}

pub const VOLUME_TARGET_USD: i128 = 100_000_000; // HFT_VOLUME §1, reporting only.
impl VolumeProgress {
    /// A report can enter the decision chain only at its reconciled closing
    /// cut. On a subsequent restart within the same run, only the already
    /// journaled value survives the loss of that closing boundary.
    pub fn matches_close(&self, state: &crate::engine::State) -> bool {
        let Some(close) = state.operating_ledger.closing.as_ref() else { return false };
        close.completed_ns == self.as_of_ns
            && close.position == 0
            && close.wal_anchor.as_ref().is_some_and(|a| a.chain_sha256 == self.closing_chain_sha256)
            && state.ledger.gross_execution_atoms() == Some(self.gross_execution_atoms)
            && self.required_rate(state, self.as_of_ns).is_some()
    }

    /// Settlement units per calendar second. New bookings outside the
    /// projection's conversion window invalidate it in book_execution.
    pub(crate) fn required_rate(&self, state: &crate::engine::State, now: u64) -> Option<f64> {
        let contract = &state.config.contract;
        let id = &contract.identity;
        if let Some(close) = state.operating_ledger.closing.as_ref()
            && (close.completed_ns != self.as_of_ns
                || close.wal_anchor.as_ref().is_none_or(|a| a.chain_sha256 != self.closing_chain_sha256))
        { return None; }
        if self.venue != id.venue || self.account != id.account || self.instrument != id.instrument
            || self.currency != id.settlement_currency || self.money_decimals != contract.money_decimals
            || crate::journal::parse_hex(&self.closing_chain_sha256).is_none() || self.usd_nanos_per_unit <= 0
            || self.gross_execution_atoms < 0 || self.retained_atom_usd_nanos < 0
            || now < self.as_of_ns || now >= self.fx_until_ns || now >= self.target_ns
            || self.target_ns.checked_sub(self.as_of_ns)? > 30 * 86_400_000_000_000 { return None; }
        let added = state.ledger.gross_execution_atoms()?.checked_sub(self.gross_execution_atoms)?;
        if added < 0 { return None; }
        let scale = 10_i128.checked_pow(self.money_decimals.into())?;
        let target = VOLUME_TARGET_USD.checked_mul(1_000_000_000)?.checked_mul(scale)?;
        let gap = target.checked_sub(self.retained_atom_usd_nanos)?
            .checked_sub(added.checked_mul(self.usd_nanos_per_unit)?)?;
        (gap > 0).then(|| gap as f64 / scale as f64 / self.usd_nanos_per_unit as f64
            * 1e9 / (self.target_ns - now) as f64)
    }
}
