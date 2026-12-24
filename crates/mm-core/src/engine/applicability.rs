use super::*;

impl State {
    pub(super) fn current_exchange_clock(&self, now_ns: u64) -> Option<&crate::input::AuthorityObservation> {
        let endpoint = "/fapi/v1/time";
        self.authority_sources.get(endpoint).filter(|proof| {
            !self.authority_faults.contains_key(endpoint)
                && proof.receive_ns <= now_ns
                && proof.valid_until_ns.is_some_and(|until| now_ns < until)
        })
    }

    /// The current Official Mark's validity (closeout contract §3.3: per
    /// source, no shared market age): the gap-free stream's latest Mark,
    /// current until its earliest plausible exchange event time plus the
    /// stream's continuity bound (`facts::MARK_CONTINUITY_NS`, from the
    /// official publication period), and within the exchange clock proof.
    pub fn current_mark_until_ns(&self, now_ns: u64) -> Option<u64> {
        self.live_mark(now_ns).map(|(_, until)| until)
    }

    pub(super) fn live_mark(&self, now_ns: u64) -> Option<(&crate::facts::OfficialMark, u64)> {
        let (mark, source) = self.mark_source()?;
        let until = Self::mark_deadline(mark, source, self.current_exchange_clock(now_ns)?, now_ns)?;
        Some((mark, until))
    }

    pub(super) fn mark_deadline(
        mark: &crate::facts::OfficialMark, source: &crate::input::PublicCursor,
        clock: &crate::input::AuthorityObservation, now_ns: u64,
    ) -> Option<u64> {
        let (earliest_event, _) = clock.exchange_clock_bounds_ns(source.last.as_ref()?.event_ms?)?;
        if earliest_event > mark.receive_ns || mark.receive_ns > now_ns {
            return None;
        }
        let end = earliest_event.saturating_add(crate::facts::MARK_CONTINUITY_NS)
            .min(clock.valid_until_ns?);
        (now_ns < end).then_some(end)
    }

    /// Earliest expiry of depth transport and the native Mark used at this cut.
    /// Funding shares the Mark update and has separate calendar/clock bounds.
    pub fn market_applicable_until_ns(&self, now_ns: u64) -> u64 {
        let depth = self.current_depth_until_ns(now_ns).unwrap_or(now_ns);
        let mark = self.current_mark_until_ns(now_ns).unwrap_or(now_ns);
        depth.min(mark)
    }

    /// The next reset of a request window in use (`WindowState::to_reset_ms`,
    /// an upper bound on the true reset). A reset only adds request
    /// capacity: it never invalidates a decision, but it may make a plan
    /// legal that was not, so a new decision is due then.
    pub(super) fn next_window_reset_ns(inputs: &crate::control::select::ControlInputs<'_>, now_ns: u64) -> Option<u64> {
        // Reset is a wakeup hint. Only admits_commands can authorize a
        // request, and it reports unreadable counters as Unknown.
        inputs.request_windows.as_ref().ok()?.iter()
            .filter(|window| window.state.to_reset_ms > 0
                && (window.state.remaining < window.state.capacity || window.state.in_flight > 0))
            .map(|window| now_ns.saturating_add(window.state.to_reset_ms.saturating_mul(1_000_000)))
            .min()
    }

    pub(super) fn economic_review_deadline(control: &ControlSnapshot, funding_limit_ns: u64) -> u64 {
        control.valid_until_ns.min(funding_limit_ns.saturating_sub(1))
    }

    /// Ordinary quoting is ready when the installed model is current, so its
    /// structural market, FIFO, command and exit laws apply, and a current
    /// economic control with a nonflat gross domain is installed for it.
    pub fn economic_control_ready(&self, now_ns: u64) -> bool {
        self.applicable_installed_control(now_ns)
            .is_ok_and(|control| control.continuation.maximum_gross_lots > 0)
    }

    /// The one immutable Model+Value release a decision reads (final design
    /// §6.2): the installed model, its epoch, and the current control
    /// snapshot published for that model. Both are shared immutable values
    /// of this immutable state, so the hot path reads one compatible pair;
    /// a snapshot of another model is never paired with this one.
    ///
    /// The release must also have been solved under the Core's current
    /// authorization: the trace's authorization is then the Core's, not
    /// only the one the release was solved under.
    pub(super) fn compatible_release(&self, now_ns: u64) -> Result<CompatibleRelease<'_>> {
        let model = self.model.as_ref().ok_or("no installed model")?;
        let model_install = self.model_install.as_ref()
            .ok_or("Unknown: the installed model has no bound installation record")?;
        let (control, account, memory_h) = self.publication_with_account(now_ns, true)?;
        if control.model_sha256.as_str() != model.sha256()? {
            return Err("Unknown: the published value release belongs to another model".into());
        }
        if control.authorization_sha256 != self.authorization_identity()? {
            return Err("Unknown: the published value release was solved under another authorization".into());
        }
        Ok(CompatibleRelease { model, model_install, control, account, memory_h })
    }

    pub(super) fn current_publication(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        self.publication_with_account(now_ns, false).map(|(control, _, _)| control)
    }

    pub(super) fn publication_with_account(&self, now_ns: u64, need_memory: bool) -> Result<(&ControlSnapshot, ControlAccountCut, Option<Vec<Vec<f64>>>)> {
        let (control, memory_h) = self.publication_inputs(now_ns, need_memory)?;
        Ok((control, self.continuation_account(now_ns)?, memory_h))
    }

    pub(super) fn publication_inputs(&self, now_ns: u64, need_memory: bool) -> Result<(&ControlSnapshot, Option<Vec<Vec<f64>>>)> {
        let control = self.control.as_deref().ok_or("Unknown: no published continuation")?;
        if !control.covers(now_ns) {
            return Err("Unknown: local operating publication expired or not yet active".into());
        }
        let model = self.model.as_ref().ok_or("Funding validation lacks an installed model")?;
        let memory_h = if !need_memory && self.maker_funding.verified().is_some() {
            // The same installed release and immutable market already passed
            // basis, coordinate and binding validation. Time still advances.
            if control.continuation.released.is_some() {
                let market = self.market.as_deref().ok_or("Unknown: degraded market")?;
                market.memory.check_advance_time(model.model_time(now_ns)?)?;
            }
            None
        } else {
            self.checked_control_memory(model, control, now_ns, need_memory)?
        };
        self.check_inventory_funding_current(control, now_ns)?;
        Ok((control, memory_h))
    }

    pub(super) fn decayed_memory(model: &Model, market: &MarketState, now_ns: u64) -> Result<Vec<Vec<f64>>> {
        let mut memory = market.memory.as_ref().clone();
        memory.advance(&model.market.parameters, model.model_time(now_ns)?)?;
        Ok(memory.h)
    }

    /// A pending switch must use the candidate's excitation parameters
    /// on the carried memory. Recheck after any packets since the solve.
    pub fn check_control_memory(&self, model: &Model, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        self.checked_control_memory(model, control, now_ns, false).map(|_| ())
    }

    // Owned by one immutable release read. Never carried across a later cut,
    // a pending switch, or a dispatch verification.
    fn checked_control_memory(
        &self, model: &Model, control: &ControlSnapshot, now_ns: u64, need_memory: bool,
    ) -> Result<Option<Vec<Vec<f64>>>> {
        let Some(table) = &control.continuation.released else { return Ok(None) };
        table.validate_model_binding(model)?;
        let market = self.market.as_deref().filter(|m| m.degraded.is_none())
            .ok_or("Unknown: degraded market")?;
        if need_memory {
            Self::decayed_memory(model, market, now_ns).map(Some)
        } else {
            // A publication check needs the same basis, coordinates and
            // monotone time as advance, but does not consume the decayed h.
            market.memory.check_advance(&model.market.parameters, model.model_time(now_ns)?)?;
            Ok(None)
        }
    }

    pub(super) fn continuation_account(&self, now_ns: u64) -> Result<ControlAccountCut> {
        let account = self.control_account_cut(now_ns)?;
        account.funded_account.as_ref().ok_or("Unknown: continuation requires a reconciled private account")?;
        Ok(account)
    }

    /// The applicability domain of a control snapshot at the current cut.
    ///
    /// A snapshot's validity ends only at structural facts: the operating
    /// end, the next Funding window it does not price, the official clock
    /// proof and the model and market law it priced. The facts
    /// it priced are its domain, and each use checks the current facts,
    /// under their own freshness checks, against it:
    /// - Funding: the next official window lies inside the priced window,
    ///   the current forecast rate inside the priced signed rate, and the
    ///   calendar is covered through the terminal reconciliation horizon;
    /// - inventory and account: all current execution obligations fit.
    ///   Additional capacity only affects which candidates can be priced.
    /// - model and market law: checked by the callers' model identity.
    /// An installed release applies while its Funding calendar is current
    /// and the account carries confirmed, lattice-aligned obligations. It
    /// is not retired because the current portfolio or the funded domain
    /// left its lattice: each decision checks its baseline and every
    /// candidate's reachable inventory against the released lattice
    /// (`check_reachable`), so the release stays installed and serves again
    /// as soon as the portfolio is back inside, while a successor for the
    /// wider domain is built.
    pub fn check_control_applicability(&self, model: &Model, control: &ControlSnapshot, now_ns: u64) -> Result<()> {
        self.check_control_memory(model, control, now_ns)?;
        self.check_inventory_funding_current(control, now_ns)?;
        let account = self.continuation_account(now_ns)?;
        self.check_portfolio_at(&control.continuation, &account)
    }

    /// Current obligations have to fit before serving a release. Potential
    /// posts and amendments are checked separately on their joint target.
    pub fn check_continuation_obligations(
        &self, continuation: &crate::control::snapshot::LocalContinuation, now_ns: u64,
    ) -> Result<()> {
        let account = self.continuation_account(now_ns)?;
        self.check_portfolio_at(continuation, &account)
    }

    fn check_portfolio_at(
        &self, continuation: &crate::control::snapshot::LocalContinuation, account: &ControlAccountCut,
    ) -> Result<()> {
        let lot = self.config.contract.units().lot;
        let (low, high) = account.reachable;
        continuation.check_portfolio(self.ledger.position / lot, [low / lot, high / lot])
    }

    /// Applicability of the installed continuation before WAL verification.
    /// Recovery uses this to select the payload to reauthenticate.
    pub fn applicable_installed_control(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        self.installed_with_account(now_ns).map(|(control, _)| control)
    }

    /// Unlike recovery selection, serving must cover current orders and
    /// inventory. Use the same account cut that validated the publication.
    pub fn serving_installed_control(&self, now_ns: u64) -> Result<&ControlSnapshot> {
        let (control, account) = self.installed_with_account(now_ns)?;
        self.check_portfolio_at(&control.continuation, &account)?;
        Ok(control)
    }

    fn installed_with_account(&self, now_ns: u64) -> Result<(&ControlSnapshot, ControlAccountCut)> {
        self.check_model_available()?;
        let model = self.model.as_deref().ok_or("no installed model")?;
        let market = self.market.as_deref().filter(|market| market.degraded.is_none())
            .ok_or("Unknown: installed continuation lacks covered market memory")?;
        let (control, account, _) = self.publication_with_account(now_ns, false)?;
        if control.model_sha256.as_str() != market.model_sha256.as_str() || model.sha256()? != control.model_sha256.as_str() {
            return Err("installed continuation does not cover the current model".into());
        }
        Ok((control, account))
    }

    /// Check the publication order shared by control installation and model switches.
    pub fn check_control_publication_order(&self, snapshot: &ControlSnapshot, now_ns: u64) -> Result<()> {
        let publication_time = snapshot.published_at_ns;
        if !snapshot.covers(now_ns)
            || self.control_withdrawn_through_ns.is_some_and(|time| publication_time <= time)
            || self.control.as_ref().is_some_and(|installed| {
                publication_time < installed.published_at_ns
                    || !snapshot.evidence_through.covers(&installed.evidence_through)
            })
        {
            return Err("control snapshot is stale or uncommitted".into());
        }
        Ok(())
    }
}
