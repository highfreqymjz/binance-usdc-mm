//! Financial changes derived from one applied Core WAL frame.
use crate::{
    Result,
    engine::{Event, State},
    input::Fact,
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TradeChange {
    pub trade_id: u64,
    pub order_id: Option<u64>,
    pub newly_booked: bool,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BookingBatch {
    pub receive_ns: u64,
    pub trades: Vec<TradeChange>,
    pub cash: Vec<CashBooking>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedDrawdown {
    pub peak_wealth_18: i128,
    pub maximum_drawdown_18: i128,
    pub skipped_cuts: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingLedger {
    pub bookings: imbl::OrdMap<u64, BookingBatch>,
    pub first_unprojected_sequence: Option<u64>,
    pub closing: Option<crate::engine::OperatingOpening>,
    pub capital_atom_ns: i128,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_drawdown: Option<ObservedDrawdown>,
    pub decisions: usize,
    pub decisions_with_plan: usize,
    pub attempted: imbl::OrdSet<u64>,
    pub identification_orders: imbl::OrdSet<u64>,
}

impl OperatingLedger {
    /// Reconcile a closed period using only the retained bookings and boundaries.
    pub fn reconcile(&self, opening: &crate::engine::OperatingOpening) -> Result<(i128, i128)> {
        let closing = self.closing.as_ref().ok_or("operating close is missing")?;
        if self.first_unprojected_sequence.is_some() {
            return Err("operating ledger has a projection gap".into());
        }
        let exact = closing
            .trading_cash_18
            .checked_sub(opening.trading_cash_18)
            .ok_or("operating cash difference overflow")?;
        let recomputed = self
            .bookings
            .values()
            .try_fold(0_i128, |total, batch| {
                let total = batch.trades.iter().try_fold(total, |total, trade| {
                    total
                        .checked_add(trade.gross_cash_18)?
                        .checked_sub(trade.fee_delta_18)
                })?;
                batch
                    .cash
                    .iter()
                    .filter(|cash| !cash.capital)
                    .try_fold(total, |total, cash| total.checked_add(cash.amount_18))
            })
            .ok_or("operating cash recomputation overflow")?;
        Ok((exact, recomputed))
    }

    pub(crate) fn record(&mut self, sequence: u64, before: &State, event: &Event, after: &State) {
        self.record_drawdown(before, event, after);
        if self.record_metrics(before, event, after).is_err() {
            self.first_unprojected_sequence.get_or_insert(sequence);
        }
        let collect = || -> Result<BookingBatch> {
            let bookings = FrameBookings::new(before, event, after)?;
            Ok(BookingBatch {
                receive_ns: after.clock_ns,
                trades: bookings.trades().collect::<Result<_>>()?,
                cash: bookings.cash().collect::<Result<_>>()?,
            })
        };
        match collect() {
            Ok(batch) if !batch.trades.is_empty() || !batch.cash.is_empty() => {
                self.bookings.insert(sequence, batch);
            }
            Ok(_) => {}
            Err(_) => {
                self.first_unprojected_sequence.get_or_insert(sequence);
            }
        }
    }

    pub(crate) fn start_observed_drawdown(&mut self, opening_cash_18: i128) {
        self.observed_drawdown = Some(ObservedDrawdown {
            peak_wealth_18: opening_cash_18,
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
            .map(|mark| (mark.price_atoms, mark.receive_ns));
        if before.ledger == after.ledger
            && before.position_confirmed == after.position_confirmed
            && (after.ledger.position == 0 || mark_cut(before) == mark_cut(after))
        {
            return;
        }
        let wealth = |state: &State| {
            if !state.position_confirmed || state.ledger.missing_fees() != 0 {
                return None;
            }
            let decimals = state.config.contract.money_decimals;
            if state.ledger.position == 0 {
                return state.ledger.exact_trading_cash_ratio(decimals).ok().map(|(cash, _)| cash);
            }
            let mark = state.official_mark.as_ref()?;
            let maximum_age_ns = state.config.price_band_gate.maximum_mark_age_ms.checked_mul(1_000_000)?;
            if state.clock_ns.checked_sub(mark.receive_ns)? > maximum_age_ns {
                return None;
            }
            state.ledger.exact_trading_wealth(mark.price_atoms, decimals).ok()
        };
        let Some(value) = wealth(after) else {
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
                if record
                    .certificate
                    .as_ref()
                    .is_some_and(|certificate| certificate.identification)
                {
                    for command in &record.plan.commands {
                        if let crate::joint::control::Action::Post { key, .. } = &command.action {
                            self.identification_orders.insert(key.id);
                        }
                    }
                }
            }
            Event::Attempt { command_id, .. } => {
                self.attempted.insert(*command_id);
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
        let margin = contract.required_margin(contract.notional(mark.price_atoms, quantity)?)?;
        self.capital_atom_ns = margin
            .checked_mul(i128::from(elapsed_ns))
            .and_then(|slice| self.capital_atom_ns.checked_add(slice))
            .ok_or("period capital occupancy overflow")?;
        Ok(())
    }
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
    use crate::engine::{OperatingOpening, OperatingWalAnchor};

    #[test]
    fn retained_bookings_reconcile_without_market_history() -> Result<()> {
        let boundary = |sequence, cash| OperatingOpening {
            reconciliation_sha256: "reconciliation".into(),
            completed_ns: sequence,
            trading_cash_18: cash,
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
                trades: vec![TradeChange {
                    trade_id: 7,
                    order_id: Some(8),
                    newly_booked: true,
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
        assert_eq!(restored.reconcile(&opening)?, (12, 12));
        restored.first_unprojected_sequence = Some(4);
        assert!(restored.reconcile(&opening).is_err());
        Ok(())
    }
}
