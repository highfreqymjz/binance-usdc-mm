use super::*;

impl State {
    /// Capital-neutral trading wealth of the ledger at `at_ns`: the exact
    /// trading cash, and the position valued at the current Official Mark
    /// (`State::current_official_mark`) received no later than `at_ns`. A
    /// flat ledger needs no Mark. None without a confirmed position, with a
    /// fee still unknown, or without a qualified Mark for an open position.
    pub fn marked_trading_wealth(&self, at_ns: u64) -> Option<MarkedWealth> {
        if !self.position_confirmed || self.ledger.missing_fees() != 0 {
            return None;
        }
        let (trading_cash_18, _) = self.ledger
            .exact_trading_cash_ratio(self.config.contract.money_decimals).ok()?;
        let position = self.ledger.position;
        let mark = if position == 0 {
            None
        } else {
            let mark = self.current_official_mark().filter(|mark| mark.receive_ns <= at_ns)?;
            Some(OperatingMark { price_atoms: mark.price_atoms, receive_ns: mark.receive_ns, residual: mark.residual })
        };
        let marked_position_18 = match &mark {
            None => 0,
            Some(mark) => mark.position_value_18(&self.config.contract, position).ok()?,
        };
        Some(MarkedWealth { position, mark, trading_cash_18, marked_position_18 })
    }
    /// Trading wealth at the economic BBO with the same exact cash in both
    /// coordinates. The Mark and basis are independently optional, so a
    /// missing Mark need not discard an otherwise covered X observation.
    pub fn economic_wealth_at(&self, at_ns: u64) -> Result<Option<EconomicWealth>> {
        use crate::control::{
            interval::Interval,
            reward::{AccountingMark, EconomicPrice, inventory_basis},
        };
        if at_ns < self.clock_ns || !self.position_confirmed || self.ledger.missing_fees() != 0
            || !matches!(self.unallocated_inventory_lots(), Ok([0, 0]))
        {
            return Ok(None);
        }
        let contract = &self.config.contract;
        let position = self.ledger.position;
        let (cash, _) = self.ledger.exact_trading_cash_ratio(contract.money_decimals)?;
        if position == 0 {
            let zero = Interval::point(0.0);
            return EconomicWealth::from_inventory(cash, None, None, zero, Some(zero), Some(zero)).map(Some);
        }
        let Some(bbo) = self.economic_bbo_at(at_ns)? else { return Ok(None) };
        let x = EconomicPrice::from_bbo_atoms(bbo.bid, bbo.ask)?;
        let mark_observation = self.current_official_mark().filter(|mark| mark.receive_ns <= at_ns);
        let mark = mark_observation.map(AccountingMark::from_observation).transpose()?;
        EconomicWealth::from_inventory(
            cash, Some(bbo.receive_ns), mark_observation.map(|mark| mark.receive_ns),
            x.inventory_value(contract, position)?,
            mark.map(|mark| mark.inventory_value(contract, position)).transpose()?,
            mark.map(|mark| inventory_basis(contract, position, Some(x), Some(mark))).transpose()?,
        ).map(Some)
    }

    pub(super) fn capture_operating_boundary(
        &mut self,
        snapshot: &crate::recovery::Snapshot,
        report: &crate::recovery::Report,
        resuming: bool,
    ) {
        // Continuous operation: a period opens at the first complete
        // reconciliation of a run and closes at the first complete flat cut
        // after the stop was latched (the stop cancels and reduces to zero).
        // A run restarted after a closed period opens the next one. Reports
        // between any two ledger cuts read the ledger, not these bounds.
        let stopping = !resuming && self.halted.contains(SHUTDOWN_HALT);
        let reopening = self.operating_ledger.closing.is_some() && !stopping;
        let opening = self.operating_opening.is_none() || reopening;
        if (!opening && (!stopping || self.operating_ledger.closing.is_some() || snapshot.position != 0))
            || self.adapter_binding.is_none()
            || !snapshot.complete_orders
            || !snapshot.complete_fills
            || !snapshot.complete_cash
            || !report.issues.is_empty()
            || snapshot.position != self.ledger.position
            || snapshot.orders.iter().any(|order| !order.terminal)
            || !self.execution_settled()
            || self.venue_sweep.open_algo_orders != Some(0)
            || self
                .venue_sweep
                .algo_checked_ns
                .is_none_or(|time| time < snapshot.started_ns || time > snapshot.completed_ns)
        {
            return;
        }
        // A cut with a position is valued at the Official Mark (final
        // design §2: M 仅账务、保证金、Funding); a flat cut is the case
        // without a position value.
        let Some(wealth) = self.marked_trading_wealth(snapshot.completed_ns) else { return };
        let Some(cut_wealth) = wealth.trading_wealth_18() else { return };
        let Ok((ledger_cash_18, factor)) = self.ledger.exact_cash_ratio(snapshot.money_decimals) else { return };
        let (Some(venue_cash_18), Some(cash_tolerance_18)) = (
            snapshot.equivalent_cash.checked_mul(factor),
            crate::recovery::equivalent_cash_allowance_18(self, factor, snapshot.equivalent_cash_tolerance),
        ) else { return };
        let boundary = Some(OperatingOpening {
            reconciliation_sha256: report.snapshot_hash.clone(),
            completed_ns: snapshot.completed_ns,
            trading_cash_18: wealth.trading_cash_18,
            position: wealth.position,
            mark: wealth.mark,
            marked_position_18: wealth.marked_position_18,
            venue: VenueReconciliation { ledger_cash_18, venue_cash_18, cash_tolerance_18, equity: None },
            wal_anchor: None,
        });
        if opening {
            if reopening {
                let Some(prior) = self.operating_opening.take() else { return };
                self.operating_ledger.reopen(prior);
            }
            self.operating_ledger.start_observed_drawdown(cut_wealth);
            self.operating_opening = boundary;
        } else {
            // The closing cut is flat: every exit fill, fee and Funding of
            // the stop falls inside the period.
            self.operating_ledger.closing = boundary;
        }
    }

    /// The venue equity of an operating cut, from the account health
    /// granted on the cut's own account read: the same completion time and
    /// the reconciliation report it was cut at.
    pub(super) fn record_operating_venue_equity(&mut self, health: &AccountHealth) {
        let Some(report) = self.recovery.as_ref() else { return };
        let Ok(scale) = crate::RESIDUAL_DECIMALS.checked_sub(self.config.contract.money_decimals)
            .ok_or(()) else { return };
        let factor = 10i128.pow(u32::from(scale));
        for boundary in [
            &mut self.operating_opening,
            &mut self.operating_ledger.closing,
        ].into_iter().flatten() {
            if boundary.venue.equity.is_some() || boundary.completed_ns != health.observed_ns
                || boundary.reconciliation_sha256 != report.snapshot_hash
                || health.reconciled_position != boundary.position
            {
                continue;
            }
            let venue = &boundary.venue;
            let margin_balance_18 = health.equity.checked_mul(factor);
            let position_value_residual_18 = margin_balance_18
                .and_then(|equity| equity.checked_sub(venue.venue_cash_18))
                .and_then(|value| value.checked_sub(boundary.marked_position_18));
            let equity_residual_18 = margin_balance_18
                .and_then(|equity| equity.checked_sub(venue.ledger_cash_18))
                .and_then(|value| value.checked_sub(boundary.marked_position_18));
            if let (Some(margin_balance_18), Some(position_value_residual_18), Some(equity_residual_18)) =
                (margin_balance_18, position_value_residual_18, equity_residual_18)
            {
                boundary.venue.equity = Some(VenueEquity {
                    observed_ns: health.observed_ns,
                    margin_balance_18,
                    venue_mark_price: health.mark_price,
                    position_value_residual_18,
                    equity_residual_18,
                });
            }
        }
    }
    /// Bind the record that installed the current model (`model_install`).
    pub(super) fn bind_model_install(&mut self, event: &Event, sequence: u64, frame_hash: [u8; 32]) {
        if matches!(event, Event::InstallModel { .. } | Event::SwitchModel { .. }) {
            self.model_install = Some(crate::control::model::Watermark {
                sequence, chain_sha256: crate::journal::hex(&frame_hash),
            });
        }
    }
    pub(super) fn bind_operating_boundary(&mut self, sequence: u64, frame_hash: [u8; 32]) {
        for boundary in [
            &mut self.operating_opening,
            &mut self.operating_ledger.closing,
        ].into_iter().flatten().filter(|boundary| boundary.wal_anchor.is_none())
        {
            boundary.wal_anchor = Some(OperatingWalAnchor {
                sequence,
                chain_sha256: crate::journal::hex(&frame_hash),
            });
        }
    }
    pub(super) fn record_operating_bookings(&mut self, sequence: u64, before: &State, event: &Event) {
        let mut projection = std::mem::take(&mut self.operating_ledger);
        projection.record(sequence, before, event, self);
        self.operating_ledger = projection;
    }
    // Only BeginPublicStudy can establish a learning origin without
    // a service identity. No authority or account state may accompany it.
    pub fn public_study(&self) -> bool {
        self.learning_origin.is_some() && self.service_identity.is_none()
            && self.config.mandate.operating.is_none() && self.adapter_binding.is_some()
            && self.halted.contains("reconciliation_required")
            && !self.position_confirmed && self.recovery.is_none()
            && self.control.is_none() && self.ledger.position == 0
            && self.ledger.trade_count() == 0
    }

    /// Require settled facts before removing the model used by protection.
    pub fn check_model_retirement(&self, now_ns: u64) -> Result<()> {
        // Inventory may be carried across epochs: the ledger and the
        // independent protection do not depend on the model, and the next
        // epoch's publication values the position again (section 9). Requiring
        // flat inventory left a Trader restarted with a position unable to
        // retire the epoch its restart gap ended, so no model could ever be
        // installed to manage that position. Resting orders and unresolved
        // commands belong to the epoch that chose them and must settle first.
        if !self.execution_settled() {
            return Err("model epoch retirement requires settled execution".into());
        }
        // Study epochs replace only market memory. The execution check
        // above applies even here. No production account gate changes.
        if self.public_study() { return Ok(()); }
        if !self.position_confirmed
                || self
                    .recovery
                    .as_ref()
                    .is_none_or(|report| !report.issues.is_empty())
                || self.reconciled(now_ns).is_err()
        {
            return Err(
                "model epoch retirement requires authoritative account reconciliation".into(),
            );
        }
        Ok(())
    }
}
