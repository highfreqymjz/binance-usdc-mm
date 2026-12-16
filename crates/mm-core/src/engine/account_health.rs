use super::*;

impl State {
    pub(crate) fn reconciled(&self, now: u64) -> Result<&AccountHealth> {
        let health = self
            .health
            .as_ref()
            .ok_or("Unknown: missing reconciled account facts")?;
        if now < health.observed_ns
            || now >= health.valid_until_ns
            || self.ledger.missing_fees() != 0
            || health.reconciled_position != self.ledger.position
            || self.halted.contains("reconciliation_required")
        {
            return Err("Unknown: stale or unresolved core facts".into());
        }
        Ok(health)
    }
    /// A pending request still needs valid health but already owns the
    /// in-flight slot. A new attempt must also be able to claim that slot.
    /// This check never advances the authoritative clock or generation.
    pub fn renewal_health_deadline(&self, now: u64, admission_ns: u64, pending: bool) -> Result<Option<u64>> {
        let end = now.checked_add(admission_ns).ok_or("renewal admission overflow")?;
        let Ok(health) = self.healthy(end) else { return Ok(None) };
        if now < health.observed_ns { return Ok(None); }
        let Some(feeds) = &self.system_health else { return Ok(None) };
        let deadline = [
            health.valid_until_ns, health.public_valid_until_ns, health.private_valid_until_ns,
            health.transport_valid_until_ns, feeds.book.valid_until_ns.unwrap_or(0),
            feeds.private.valid_until_ns.unwrap_or(0), feeds.account.valid_until_ns.unwrap_or(0),
        ].into_iter().min().ok_or("empty health deadlines")?;
        if end >= deadline { return Ok(None); }
        let mut safety = self.safety.clone();
        let rules = self.config.contract.identity.rules_version;
        safety.tick(now / 1_000_000)?;
        if !safety.healthy(rules) || (!pending && safety.renewal_in_flight()) {
            return Ok(None);
        }
        safety.tick(end / 1_000_000)?;
        Ok(safety.healthy(rules).then_some(deadline))
    }

    pub(super) fn healthy(&self, now: u64) -> Result<&AccountHealth> {
        self.check_risk_feeds(now)?;
        self.reconciled(now)
    }

    pub(super) fn check_risk_feeds(&self, now: u64) -> Result<()> {
        if !self.halted.is_empty() {
            return Err("core risk halt active".into());
        }
        if let Some(h) = &self.system_health
            && let Some((name, feed)) = h.risk_blocker(now)
        {
            return Err(format!("Unknown: unusable risk feed {name} {:?}, expired_ns={:?}",
                feed.status, feed.valid_until_ns.map(|end| now.saturating_sub(end))));
        }
        Ok(())
    }

    pub(super) fn units(&self, price: i64, lots: i64) -> Result<(i64, i64)> {
        Ok((
            price
                .checked_mul(self.config.contract.units().tick)
                .ok_or("price overflow")?,
            lots.checked_mul(self.config.contract.units().lot)
                .ok_or("quantity overflow")?,
        ))
    }
    /// The latest mark: the official mark when it was received after the
    /// account health, else the health's own.
    pub(super) fn latest_mark(&self) -> Option<i64> {
        match (&self.health, &self.official_mark) {
            (Some(h), Some(m)) if m.receive_ns > h.observed_ns => Some(m.price_atoms),
            (Some(h), _) => Some(h.mark_price),
            (None, m) => m.as_ref().map(|m| m.price_atoms),
        }
    }
    /// Enclose the latest Mark in integer price atoms. The upper end
    /// bounds margin and long liquidation slippage. The lower end
    /// bounds short cover slippage and the loss on a pending bid.
    pub(super) fn risk_marks(&self, h: &AccountHealth) -> Result<[i64; 2]> {
        match &self.official_mark {
            Some(mark) if mark.receive_ns > h.observed_ns =>
                Ok([mark.floor_ticks(1)?, mark.margin_atoms()?]),
            _ => Ok([h.mark_price; 2]),
        }
    }

    pub(super) fn exit_reference(&self, h: &AccountHealth, position: i64) -> Result<i64> {
        Ok(self.risk_marks(h)?[usize::from(position >= 0)])
    }

    /// The account health judged at the latest mark (`latest_mark`): the
    /// account equity follows the latest Mark; free margin and isolated
    /// collateral only credit increases after private reconciliation. A market frame thus never clears the
    /// account health (FINAL_SYSTEM_DESIGN 15.6.1), and nothing that
    /// depends on the mark is judged at an older one.
    pub(super) fn marked(&self, h: &AccountHealth) -> Result<AccountHealth> {
        let [lower, upper] = self.risk_marks(h)?;
        let adverse = if self.ledger.position > 0 { lower } else { upper };
        let value = if adverse == 0 { 0 } else { self.ledger.marked_position(adverse)? };
        let mut updated = h.clone();
        if let Some(cut) = h.isolated_account {
            // The isolated PnL belongs to the position-risk response's own
            // Mark. Take the endpoint giving the largest possible loss.
            let anchor = cut.position_mark[usize::from(self.ledger.position > 0)];
            let loss = value
                .checked_sub(self.ledger.marked_position(anchor)?)
                .ok_or("isolated mark change overflow")?.min(0);
            updated.position_equity = Some(cut.position_equity()?[0]
                .checked_add(loss).ok_or("position equity overflow")?);
        }
        if lower == h.mark_price && upper == h.mark_price {
            return Ok(updated);
        }
        let change = value
            .checked_sub(self.ledger.marked_position(h.mark_price)?)
            .ok_or("mark change overflow")?;
        let loss = change.min(0);
        let held = self
            .ledger
            .position
            .checked_abs()
            .ok_or("position overflow")?;
        // The venue's margin of the held position moves with the Mark; the
        // safety exit liability is the observed book's, charged where the
        // health is checked (`State::safety_health`), not in free margin.
        let margin = |price| -> Result<i128> {
            self.config
                .contract
                .margin_requirement(self.config.contract.notional(price, held)?)
        };
        let rise = margin(upper)?
            .checked_sub(margin(h.mark_price)?)
            .ok_or("margin change overflow")?
            .max(0);
        updated.mark_price = upper;
        updated.equity = h.equity.checked_add(change).ok_or("equity overflow")?;
        updated.free_margin = h
            .free_margin
            .checked_add(loss)
            .and_then(|m| m.checked_sub(rise))
            .ok_or("free margin overflow")?;
        if h.isolated_account.is_none() {
            updated.position_equity = h
                .position_equity
                .map(|own| own.checked_add(loss).ok_or("position equity overflow"))
                .transpose()?;
        }
        Ok(updated)
    }
    /// The safety interlock's view of the account health at the latest mark.
    pub(super) fn safety_health(&self, h: &AccountHealth) -> Result<crate::safety::Health> {
        let marked = self.marked(h)?;
        let notional = self.config.contract.notional(
            marked.mark_price,
            self.ledger
                .position
                .checked_abs()
                .ok_or("position overflow")?,
        )?;
        // Account facts are evidence and are never refused here: a held
        // position whose exit liability is not certifiable on the observed
        // book (`State::exit_liability`) leaves the interlock unhealthy, so
        // no new risk is sent, while cancels and reductions go on.
        let (isolated_equity, margin) = self.position_margin_without_exit(&marked, notional)?;
        let maintenance_and_exit = match self.exit_liability(
            self.ledger.position, self.exit_reference(&marked, self.ledger.position)?,
        ) {
            Ok(exit) => Some(margin.checked_add(exit).ok_or("margin reserve overflow")?),
            Err(reason) if reason.starts_with("Unknown") => None,
            Err(reason) => return Err(reason),
        };
        Ok(crate::safety::Health {
            observed_at_ms: h.observed_ns / 1_000_000,
            public_valid_until_ms: h.public_valid_until_ns / 1_000_000,
            private_valid_until_ms: h.private_valid_until_ns / 1_000_000,
            account_valid_until_ms: h.valid_until_ns / 1_000_000,
            transport_valid_until_ms: h.transport_valid_until_ns / 1_000_000,
            book_epoch: h.book_epoch,
            book_sequence: h.book_sequence,
            mark: marked.mark_price,
            rules_version: self.config.contract.identity.rules_version,
            isolated_equity,
            maintenance_and_exit,
            free_margin: marked.free_margin,
        })
    }
    /// Peak marked trading loss since the operating opening. Transfers are
    /// excluded by the trading ledger. This statistic never gates trading.
    pub(super) fn observe_trading_loss(&mut self, mark: OperatingMark) -> Result<()> {
        let Some(opening) = &self.operating_opening else {
            return Ok(());
        };
        let decimals = self.config.contract.money_decimals;
        let factor = 10_i128.pow(u32::from(crate::RESIDUAL_DECIMALS - decimals));
        if self.ledger.missing_fees() != 0 || self.operating_ledger.closing.is_some() {
            return Ok(());
        }
        let opening = opening.trading_wealth_18()?;
        let (cash, _) = self.ledger.exact_trading_cash_ratio(decimals)?;
        // An unrepresentable sub-settlement observation cannot update a
        // diagnostic and must not reject the venue frame.
        let Ok(position) = mark.position_value_18(&self.config.contract, self.ledger.position) else {
            return Ok(());
        };
        let loss = cash.checked_add(position).and_then(|wealth| opening.checked_sub(wealth))
            .ok_or("trading loss overflow")?;
        let loss = loss.div_euclid(factor)
            .checked_add(i128::from(loss.rem_euclid(factor) != 0))
            .ok_or("trading loss rounding overflow")?;
        self.safety.consumed_loss = self.safety.consumed_loss.max(loss);
        Ok(())
    }

    /// Dedicated account equity in the BBO coordinate, from the current
    /// committed private cut. Used to invalidate an incompatible publication.
    pub fn reconciled_economic_wealth(&self) -> Result<crate::control::interval::Interval> {
        self.economic_equity_at_account(self.economic_bbo_at(self.clock_ns)?)
    }

    pub(super) fn economic_equity_at_account(
        &self, bbo: Option<&crate::facts::Ticker>,
    ) -> Result<crate::control::interval::Interval> {
        use crate::control::{interval::Interval, reward::{AccountingMark, EconomicPrice, inventory_basis}};
        // Move directly from the private equity and its own Mark to X.
        // The conservative margin price and adverse equity use different
        // endpoints and cannot serve as one accounting observation.
        let health = self.reconciled(self.clock_ns)?;
        if !self.position_confirmed || self.clock_ns >= health.private_valid_until_ns {
            return Err("Unknown: operating wealth needs current reconciled private evidence".into());
        }
        let contract = &self.config.contract;
        let equity = Interval::from_integer(health.equity)
            .div_positive(Interval::from_integer(10_i128.pow(u32::from(contract.money_decimals))))?;
        let x = bbo.map(|ticker| EconomicPrice::from_bbo_atoms(ticker.bid, ticker.ask)).transpose()?;
        let exact_mark = i128::from(health.mark_price)
            .checked_mul(10_i128.pow(u32::from(crate::facts::MARK_EXACT_SCALE)))
            .ok_or("account Mark scale overflow")?;
        let mark = AccountingMark::from_exact_atoms(exact_mark)?;
        equity.add(inventory_basis(contract, self.ledger.position, x, Some(mark))?)
    }
}
