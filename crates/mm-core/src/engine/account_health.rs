use super::*;

impl State {
    /// Withdraw both the verified snapshot and any fill-derived substitute.
    /// Fee completion alone can preserve a pending unpriced maker basis.
    pub(super) fn invalidate_account_basis(&mut self) {
        self.health = None;
        self.booked = None;
        self.safety.health = None;
    }

    pub(super) fn require_account_refresh(&mut self) {
        self.position_confirmed = false;
        self.invalidate_account_basis();
        self.halted.insert("account_refresh_required".into());
    }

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
        self.basis_at(now)
    }

    /// The account facts admission is judged on: the verified health, else
    /// the booked basis (`BookedAccount`) while nothing but the fills it
    /// was derived from has changed since that health. A halt, an
    /// unconfirmed position, an unreported fee, any later trade or cash
    /// event, or a book resynchronisation ends it; so does every validity
    /// of the health it came from, which the callers judge at their own
    /// clock exactly as they do for the verified health.
    pub fn account_basis(&self) -> Option<&AccountHealth> {
        if self.health.is_some() {
            return self.health.as_ref();
        }
        let booked = self.booked.as_ref()?;
        let health = &booked.health;
        (booked.unpriced.is_none()
            && self.halted.is_empty()
            && self.position_confirmed
            && self.ledger.missing_fees() == 0
            && self.ledger.trade_count() == booked.trades
            && self.ledger.cash_event_count() == booked.cash_events
            && self.ledger.position == health.reconciled_position
            && self.book.invalid.is_none()
            && self.book.epoch == health.book_epoch)
            .then_some(health)
    }

    /// `reconciled` for the verified health; the booked basis inside the
    /// account validity of the health it was derived from.
    pub(super) fn basis_at(&self, now: u64) -> Result<&AccountHealth> {
        if self.health.is_some() {
            return self.reconciled(now);
        }
        let health = self.account_basis().ok_or("Unknown: missing reconciled account facts")?;
        if now < health.observed_ns || now >= health.valid_until_ns {
            return Err("Unknown: stale or unresolved core facts".into());
        }
        Ok(health)
    }

    /// Only a pure unwind is admitted on the booked basis: every reachable
    /// inventory lies between the booked position and flat, so no prefix
    /// needs margin or equity beyond what the held position already has.
    /// Anything that can add inventory or gross obligation waits for the
    /// verified health. The booked free margin of zero refuses the same
    /// commands through `AccountMargin::check_obligations`; this states the
    /// reason and does not depend on a rounding of that requirement.
    pub(super) fn check_booked_scope(&self, (low, high): (i64, i64)) -> Result<()> {
        if self.health.is_none() && !only_unwinds(self.ledger.position, low, high) {
            return Err("Unknown: exposure beyond the booked position awaits the account refresh".into());
        }
        Ok(())
    }

    /// The booked basis after `trade` moved the position by `delta` on the
    /// account `before` (the basis before the booking, at its latest mark).
    /// None when the engine holds no rule for the amounts: a fill that
    /// reduces or reverses the position (the venue's release of isolated
    /// margin and realised profit is not an engine fact), a taker or forced
    /// execution, a cross-margined account.
    ///
    /// For a Maker fill that opens or extends the position:
    /// - equity: the fill is marked at `before.mark_price`; only a loss
    ///   against that mark is taken, a gain is not credited.
    /// - free margin: zero. The venue reports available balance as a
    ///   non-negative amount and the engine holds no rule for its change on
    ///   a fill, so nothing above that floor is claimed, at any mark
    ///   (`marked`). The frozen-order proof is dropped with it.
    /// - isolated equity: the venue moves the fill's initial margin into
    ///   the position's own wallet, the rule `FundedExposureBase::check`
    ///   admitted the order on, at the lower of the fill price and the
    ///   mark bounds; the same loss against the mark is taken from it.
    /// The validities, observation time and facts version are `before`'s.
    fn booked_after(&self, before: &AccountHealth, trade: &Trade, delta: i64) -> Option<AccountHealth> {
        let contract = &self.config.contract;
        let own = before.position_equity?;
        let held = before.reconciled_position;
        if trade.maker == Some(false)
            || trade.forced_close_reason.is_some()
            || !matches!(trade.side, -1 | 1)
            || trade.quantity <= 0
            || delta != trade.side.checked_mul(trade.quantity)?
            || held.checked_add(delta)? != self.ledger.position
            || (held != 0 && held.signum() != trade.side)
            || own < 0
            || !self.position_confirmed
            || !self.halted.is_empty()
        {
            return None;
        }
        let mark = before.mark_price;
        let gap = mark.checked_sub(trade.price)?;
        let loss = if gap.signum() * trade.side < 0 {
            contract.notional(gap.checked_abs()?, trade.quantity).ok()?
        } else {
            0
        };
        let lower = self.risk_marks(before).ok()?[0];
        let posted = contract
            .margin_requirement(contract.notional(trade.price.min(lower).min(mark), trade.quantity).ok()?)
            .ok()?;
        let equity = before.equity.checked_sub(loss)?;
        if equity < 0 {
            return None;
        }
        Some(AccountHealth {
            equity,
            free_margin: 0,
            reserved_orders: None,
            position_equity: Some(own.checked_add(posted)?.checked_sub(loss)?),
            isolated_account: None,
            reconciled_position: self.ledger.position,
            ..before.clone()
        })
    }

    /// Called by the Fill reducer after the ledger and the order booked
    /// `trade` and the verified health was retired. `before` is
    /// `account_basis` as it was before the booking, at its latest mark.
    pub(super) fn carry_booked_fill(&mut self, before: &AccountHealth, trade: &Trade, delta: i64) {
        let unpriced = match (trade.fee, trade.fee_residual) {
            (Some(0), 0) if trade.maker == Some(true) => None,
            (None, _) => Some(trade.id),
            // A charged or rebated fee moves cash in a wallet the engine
            // does not attribute before the account is read again.
            _ => return,
        };
        let Some(health) = self.booked_after(before, trade, delta) else { return };
        self.booked = Some(BookedAccount {
            health,
            trades: self.ledger.trade_count(),
            cash_events: self.ledger.cash_event_count(),
            unpriced,
        });
        self.arm_booked_basis();
    }

    /// The fee-bearing report of a trade already booked without its fee.
    /// The booked basis survives only a zero Maker fee on that very trade.
    pub(super) fn settle_booked_fee(&mut self, trade: &Trade) {
        let settled = trade.fee == Some(0)
            && trade.fee_residual == 0
            && trade.maker == Some(true)
            && trade.forced_close_reason.is_none();
        match &mut self.booked {
            Some(booked) if settled && booked.unpriced == Some(trade.id) => booked.unpriced = None,
            _ => self.booked = None,
        }
        self.arm_booked_basis();
    }

    /// The safety interlock's view of the booked basis, or none. Lower
    /// bounds never latch a margin halt: a basis that does not cover the
    /// held position's maintenance and exit is dropped and the refresh
    /// decides.
    fn arm_booked_basis(&mut self) {
        if self.health.is_some() {
            return;
        }
        self.safety.health = None;
        let Some(view) = self.account_basis().cloned().and_then(|health| self.safety_health(&health).ok()) else {
            if self.booked.as_ref().is_some_and(|booked| booked.unpriced.is_none()) {
                self.booked = None;
            }
            return;
        };
        self.safety.health = Some(view);
        if self.safety.check_margin().is_err() {
            self.safety.health = None;
            self.booked = None;
        }
    }

    pub(super) fn check_risk_feeds(&self, now: u64) -> Result<()> {
        if !self.halted.is_empty() {
            return Err("core risk halt active".into());
        }
        if let Some(h) = &self.system_health
            && let Some((name, feed)) = h.risk_blocker(now)
            // The account feed is derived from the verified health alone
            // and is Missing from a booked fill until the refresh. The
            // booked basis stands in for it, under its own validity
            // (`basis_at`), only in that state: an account update the
            // session could not pair with a booked trade makes the feed
            // Invalid, and an expired health makes it Stale. The book and
            // private feeds precede it in `risk_blocker` and are usable.
            && !(name == "account"
                && feed.status == crate::health::FeedStatus::Missing
                && self.health.is_none()
                && self.account_basis().is_some())
        {
            if name == "account" && feed.status == crate::health::FeedStatus::Missing {
                let cause = if self.health.is_some() { "feed awaiting verified snapshot" }
                    else if !self.position_confirmed { "position unconfirmed" }
                    else if self.ledger.missing_fees() != 0 { "fee outstanding" }
                    else if self.booked.is_none() { "no carryable fill basis" }
                    else { "booked basis invalidated" };
                return Err(format!("Unknown: unusable risk feed account Missing, {cause}"));
            }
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
        if self.health.is_none() {
            // `h` is the booked basis. Its free margin is the venue's floor
            // of zero, which holds at every mark; there is no verified
            // amount above it for a mark move to consume.
            updated.free_margin = updated.free_margin.max(0);
        }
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
        // A publication is judged against verified equity only, never the
        // booked basis' lower bound.
        self.reconciled(self.clock_ns)?;
        self.economic_equity_at_account(self.economic_bbo_at(self.clock_ns)?)
    }

    pub(super) fn economic_equity_at_account(
        &self, bbo: Option<&crate::facts::Ticker>,
    ) -> Result<crate::control::interval::Interval> {
        use crate::control::{interval::Interval, reward::{AccountingMark, EconomicPrice, inventory_basis}};
        // Move directly from the private equity and its own Mark to X.
        // The conservative margin price and adverse equity use different
        // endpoints and cannot serve as one accounting observation.
        let health = self.basis_at(self.clock_ns)?;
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
