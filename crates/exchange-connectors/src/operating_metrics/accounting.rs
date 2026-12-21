use super::*;

impl OperatingMetrics {
    /// The ledger's position as one lot held from before, opened at the
    /// Official Mark.
    pub(super) fn anchor(state: &State) -> (i64, VecDeque<Lot>) {
        let position = state.ledger.position;
        let opening = Lot {
            opened_ns: None,
            lots: position.unsigned_abs(),
            price: state.official_mark.as_ref().map(|mark| mark.price_atoms),
        };
        (position, (position != 0).then_some(opening).into_iter().collect())
    }

    /// The wealth of now and the mark value of the open lots.
    pub(super) fn wealth_of(state: &State, position: i64, open_lots: &VecDeque<Lot>) -> Wealth {
        let contract = &state.config.contract;
        let decimals = contract.money_decimals;
        let marked = state.marked_trading_wealth(state.clock_ns);
        let factor = 10i128.pow(u32::from(mm_core::RESIDUAL_DECIMALS.saturating_sub(decimals)));
        let side = i128::from(position.signum());
        // Mark the net position once at venue precision. Subtract the
        // signed FIFO cost basis in the same 10^-18 settlement units.
        let unpaired_18 = marked.as_ref().filter(|value| value.position == position).and_then(|value| {
            open_lots.iter().try_fold(value.marked_position_18, |sum, lot| {
                let lots = i64::try_from(lot.lots).ok()?;
                let entry = contract.notional(lot.price?, lots).ok()?.checked_mul(factor)?;
                sum.checked_sub(side.checked_mul(entry)?)
            })
        });
        Wealth {
            // A missing mark need not invalidate settled cash.
            cash_18: match &marked {
                Some(value) => Some(value.trading_cash_18),
                None if state.ledger.missing_fees() == 0 => state.ledger.exact_trading_cash_ratio(decimals).ok().map(|v| v.0),
                None => None,
            },
            marked_18: marked.and_then(|value| value.trading_wealth_18()),
            opening_sequence: state.operating_opening.as_ref()
                .and_then(|cut| cut.wal_anchor.as_ref()).map(|anchor| anchor.sequence),
            capital_atom_ns: state.operating_ledger.capital_atom_ns,
            unpaired_18,
            inventory_matches: position == state.ledger.position,
            projecting: state.operating_opening.is_some() && state.operating_ledger.closing.is_none()
                && state.operating_ledger.first_unprojected_sequence.is_none(),
            factor,
        }
    }

    /// One fill of the ledger, at its booking: it closes the oldest open
    /// lots of the other side, first in first out, and opens the rest.
    fn fill(&mut self, state: &State, side: i64, quantity: i64, price: i64, booked_ns: u64, latency: &mut Latency) {
        let contract = &state.config.contract;
        let mut left = quantity.unsigned_abs();
        let mut closed = Totals::default();
        while left != 0 && self.position.signum() == -side {
            let Some(lot) = self.open_lots.front_mut() else { break };
            let take = left.min(lot.lots);
            let take_signed = i64::try_from(take).unwrap_or(i64::MAX);
            let priced = lot.price.and_then(|opening| {
                Some((contract.notional(price, take_signed).ok()?, contract.notional(opening, take_signed).ok()?))
            });
            match (lot.opened_ns, priced) {
                (_, None) => closed.unpriced_closed_lots += take,
                (opened_ns, Some((exit, entry))) => {
                    // A long lot is bought at its opening and sold now.
                    let (buy, sell) = if side < 0 { (entry, exit) } else { (exit, entry) };
                    match opened_ns {
                        Some(opened_ns) => {
                            let held_ns = booked_ns.saturating_sub(opened_ns);
                            if let Some(weighted) = booked_ns.checked_sub(opened_ns)
                                .and_then(|dt| entry.checked_mul(i128::from(dt)))
                                .and_then(|x| closed.paired_entry_atom_ns.checked_add(x)) {
                                closed.paired_entry_atom_ns = weighted;
                                closed.paired_entry_atoms = closed.paired_entry_atoms.saturating_add(entry);
                            } else {
                                closed.holding_clock_errors += 1;
                            }
                            closed.closed_lots += take;
                            closed.closed_lot_ns = closed.closed_lot_ns.saturating_add(u128::from(take) * u128::from(held_ns));
                            closed.paired_buy_notional_atoms += buy;
                            closed.paired_sell_notional_atoms += sell;
                            closed.paired_spread_atoms += sell - buy;
                            latency.record(Stage::Holding, held_ns);
                        }
                        None => {
                            closed.inherited_closed_lots += take;
                            closed.inherited_close_atoms += sell - buy;
                        }
                    }
                }
            }
            lot.lots -= take;
            left -= take;
            self.position += side * take_signed;
            if lot.lots == 0 {
                self.open_lots.pop_front();
            }
        }
        if left != 0 {
            self.open_lots.push_back(Lot { opened_ns: Some(booked_ns), lots: left, price: Some(price) });
            self.position += side * i64::try_from(left).unwrap_or(i64::MAX);
        }
        self.each(|totals| {
            totals.opened_lots += left;
            totals.closed_lots += closed.closed_lots;
            totals.closed_lot_ns = totals.closed_lot_ns.saturating_add(closed.closed_lot_ns);
            totals.holding_clock_errors += closed.holding_clock_errors;
            match (totals.paired_entry_atom_ns.checked_add(closed.paired_entry_atom_ns),
                totals.paired_entry_atoms.checked_add(closed.paired_entry_atoms)) {
                (Some(weighted), Some(amount)) => {
                    totals.paired_entry_atom_ns = weighted;
                    totals.paired_entry_atoms = amount;
                }
                _ => totals.holding_clock_errors += 1,
            }
            totals.paired_buy_notional_atoms += closed.paired_buy_notional_atoms;
            totals.paired_sell_notional_atoms += closed.paired_sell_notional_atoms;
            totals.paired_spread_atoms += closed.paired_spread_atoms;
            totals.inherited_closed_lots += closed.inherited_closed_lots;
            totals.inherited_close_atoms += closed.inherited_close_atoms;
            totals.unpriced_closed_lots += closed.unpriced_closed_lots;
        });
    }

    /// Counts the booking batches committed since the last one counted.
    pub(super) fn book(&mut self, state: &State, latency: &mut Latency) {
        let mut through = self.booked_through;
        let mut added = Economics::default();
        let read = state.operating_ledger.visit_bookings_after(self.booked_through, |sequence, batch| {
            through = Some(sequence);
            let prior = self.position;
            let mut fills = 0usize;
            for trade in &batch.trades {
                let fill = match state.ledger.lookup_trade(trade.trade_id) {
                    Ok(fill) => fill,
                    Err(_) => {
                        self.each(|totals| totals.booking_read_errors += 1);
                        None
                    }
                };
                // Local observation immediately preceding the booking batch.
                // Never infer exchange-time queue priority from this flag.
                let reverse = fill.as_ref().filter(|_| trade.newly_booked && self.held.authorized)
                    .map(|f| if f.side > 0 { ASK } else { BID });
                let resting = reverse.map(|s| self.held.quotes[s] == Quote::Resting);
                if self.touch_log.enabled() {
                    self.touch_log.emit(Event::new(Category::Operating, Reason::FillBooking)
                        .state_sequence(state.sequence)
                        .diagnostic(serde_json::json!({
                            "booking_sequence": sequence, "receive_ns": batch.receive_ns,
                            "trade_id": trade.trade_id, "order_id": trade.order_id,
                            "execution_ms": trade.execution_ms, "maker": trade.maker,
                            "newly_booked": trade.newly_booked,
                            "reverse_resting_before_booking": resting,
                            "gross_cash_18": trade.gross_cash_18.to_string(),
                            "fee_delta_18": trade.fee_delta_18.to_string(),
                            "fee_known": fill.as_ref().is_some_and(|f| f.fee.is_some()),
                            "native_trade_id": fill.as_ref().and_then(|f| f.native_trade_id),
                            "order_effective_ms": fill.as_ref().and_then(|f| {
                                state.generation_effective_ms(f.managed_order_id?, f.managed_order_generation?)
                            }),
                            "generation": fill.as_ref().and_then(|f| f.managed_order_generation),
                            "side": fill.as_ref().map(|f| f.side),
                            "price_atoms": fill.as_ref().map(|f| f.price),
                            "quantity_atoms": fill.as_ref().map(|f| f.quantity)
                        })));
                }
                added.fees_18 = added.fees_18.saturating_add(trade.fee_delta_18);
                if !trade.newly_booked {
                    added.rebooked_fills += 1;
                    if trade.maker.is_some()
                        && let Some(original) = self.pending_roles.remove(trade.trade_id).unwrap_or_else(|_| {
                            self.each(|totals| totals.booking_read_errors += 1);
                            None
                        })
                    {
                        self.run.economics.classify(trade.maker, trade.notional_atoms, true);
                        if self.window_after.is_none_or(|after| original > after) {
                            self.window.economics.classify(trade.maker, trade.notional_atoms, true);
                        }
                    }
                    continue;
                }
                fills += 1;
                match fill {
                    Some(fill) => {
                        if let Some(id) = trade.order_id {
                            self.sides[usize::from(fill.side > 0)].booked_fill = Some((id,batch.receive_ns));
                        }
                        self.fill(state, fill.side, fill.quantity, fill.price, batch.receive_ns, latency);
                        if let (Some(s), Some(already)) = (reverse, resting) {
                            self.each(|t| {
                                t.fills_reverse_observed += 1;
                                t.fills_with_reverse_resting += u64::from(already);
                            });
                            if self.reverse_since.is_some_and(|(side, _)| self.position == 0
                                || (side == ASK) != (self.position > 0)) {
                                self.reverse_since = None;
                                self.each(|t| t.reverse_closed_before_refill += 1);
                            }
                            if !already && self.position.signum() == fill.side {
                                self.reverse_since.get_or_insert((s, batch.receive_ns));
                            }
                        }
                    }
                    None => {
                        self.release_window = None;
                        self.release_run = None;
                        self.each(|totals| totals.unresolved_fills += 1);
                    }
                }
                added.gross_cash_18 = added.gross_cash_18.saturating_add(trade.gross_cash_18);
                // A buy pays cash: its gross execution cash is negative.
                if trade.gross_cash_18 < 0 {
                    added.buy_notional_atoms = added.buy_notional_atoms.saturating_add(trade.notional_atoms);
                } else {
                    added.sell_notional_atoms = added.sell_notional_atoms.saturating_add(trade.notional_atoms);
                }
                if trade.maker.is_none()
                    && self.pending_roles.insert(trade.trade_id, sequence, state.calibration_index_budget_bytes()).is_err()
                {
                    self.each(|totals| totals.booking_read_errors += 1);
                }
                self.each(|totals| totals.economics.classify(trade.maker, trade.notional_atoms, false));
            }
            if fills != 0 {
                // Only the net change of an indivisible batch starts or
                // ends a spell. The FIFO attribution above remains per fill.
                let net = i128::from(self.position) - i128::from(prior);
                for slot in [&mut self.release_window, &mut self.release_run] {
                    if let Some(clock) = slot && clock.batch(batch.receive_ns, net, fills).is_err() {
                        *slot = None;
                    }
                }
            }
            for booking in &batch.cash {
                if booking.capital {
                    added.capital_18 = added.capital_18.saturating_add(booking.amount_18);
                } else if mm_core::input::is_funding_cash_identity(&booking.identity) {
                    added.funding_receipts += 1;
                    added.funding_18 = added.funding_18.saturating_add(booking.amount_18);
                } else {
                    added.other_cash_18 = added.other_cash_18.saturating_add(booking.amount_18);
                }
            }
        });
        if read.is_err() {
            self.release_window = None;
            self.release_run = None;
            self.each(|totals| totals.booking_read_errors += 1);
        }
        if through == self.booked_through {
            return;
        }
        self.booked_through = through;
        self.each(|totals| {
            let e = &mut totals.economics;
            e.rebooked_fills += added.rebooked_fills;
            e.buy_notional_atoms = e.buy_notional_atoms.saturating_add(added.buy_notional_atoms);
            e.sell_notional_atoms = e.sell_notional_atoms.saturating_add(added.sell_notional_atoms);
            e.gross_cash_18 = e.gross_cash_18.saturating_add(added.gross_cash_18);
            e.fees_18 = e.fees_18.saturating_add(added.fees_18);
            e.funding_receipts += added.funding_receipts;
            e.funding_18 = e.funding_18.saturating_add(added.funding_18);
            e.other_cash_18 = e.other_cash_18.saturating_add(added.other_cash_18);
            e.capital_18 = e.capital_18.saturating_add(added.capital_18);
        });
    }
}
