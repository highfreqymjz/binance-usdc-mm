use super::*;

impl State {
    pub fn confirmed_order_margin(&self, amount: i128) -> Option<ConfirmedOrderMargin> {
        if amount <= 0 || self.active_orders().len() > 2 { return None; }
        let mut sides = [None; 2];
        for (&id, managed) in self.active_orders() {
            let order = &managed.order;
            if managed.reduce_only || order.pending != Pending::None || order.terminal { return None; }
            let remaining = order.total.checked_sub(order.filled)?;
            let slot = usize::from(order.side < 0);
            if remaining <= 0 || sides[slot].is_some() { return None; }
            sides[slot] = Some(ReservedGeneration {
                id, generation: managed.generation, price: managed.price, remaining,
            });
        }
        sides.iter().any(Option::is_some).then_some(ConfirmedOrderMargin { amount, sides })
    }

    // Only subtract principal already secured for the very same order.
    // An aggregate cannot be apportioned after one member changes. New
    // siblings, counterquote capacity and exit costs get no credit.
    fn prepaid_order_margin(&self, health: &AccountHealth, obligations: Obligations<'_>) -> Result<i128> {
        let Some(proof) = health.reserved_orders else { return Ok(0) };
        let mut covered = 0i128;
        for (slot, member) in proof.sides.iter().enumerate() {
            let Some(bound) = member else { continue };
            let Some(current) = self.orders.get(&bound.id) else { return Ok(0) };
            let side = if slot == 0 { 1 } else { -1 };
            if current.generation != bound.generation || current.price != bound.price
                // A cancel cannot enlarge or reprice the confirmed order.
                // Until its outcome, both the full obligation and the
                // matching frozen principal remain in the same cut. Never
                // infer a release of funds or bind a new proof mid-cancel.
                || !matches!(current.order.pending, Pending::None | Pending::Cancel)
                || current.order.terminal || current.reduce_only
                || current.order.side != side || current.order.total.checked_sub(current.order.filled) != Some(bound.remaining)
                || !obligations.iter().any(|(id, d)| id == bound.id && d.side == side
                    && d.size == i128::from(bound.remaining) && d.prices == OwnPrices::one(bound.price))
            { return Ok(0); }
            let principal = self.config.contract.opening_order_margin(
                self.ledger.position, side as i8, bound.remaining, bound.price.min(health.mark_price))?;
            covered = covered.checked_add(principal).ok_or("confirmed margin overflow")?;
        }
        Ok(covered.min(proof.amount))
    }

    fn add_exposure(
        &self, base: &mut FundedExposureBase, sides: &mut [bool; 2],
        id: u64, display: &OwnDisplay, quantity: i64,
    ) -> Result<()> {
        if self.orders.get(&id).is_some_and(|order| order.reduce_only) {
            return Err("new exposure awaits settlement of reduce-only obligations".into());
        }
        base.add_obligation(self, display, quantity)?;
        if std::mem::replace(&mut sides[usize::from(display.side > 0)], true) {
            return Err("more than one executable ordinary order on a side".into());
        }
        Ok(())
    }

    fn funded_margin_and_price_from(
        &self,
        health: &AccountHealth,
        obligations: Obligations<'_>,
        mut exposure: Option<&mut FundedExposureBase>,
    ) -> Result<(AccountMargin, i64)> {
        let mut margin =
            AccountMargin::at_position(health, self.ledger.position);
        margin.prepaid = self.prepaid_order_margin(health, obligations)?;
        // Preserve error precedence: all margin errors precede exposure failures.
        let mut exposure_result: Result<()> = Ok(());
        let mut sides = [false; 2];
        let mut worst_price = health.mark_price;
        for (id, display) in obligations.iter() {
            let quantity = i64::try_from(display.size).map_err(|_| "obligation quantity overflow")?;
            for open_price in display.prices.iter() {
                worst_price = worst_price.max(open_price);
            }
            if let Some(base) = exposure.as_deref_mut() {
                exposure_result = exposure_result.and_then(|()|
                    self.add_exposure(base, &mut sides, id, display, quantity));
            }
        }
        exposure_result?;
        Ok((margin, worst_price))
    }

    pub(super) fn control_account_cut(&self, now_ns: u64) -> Result<ControlAccountCut> {
        let account = self.account_obligations(now_ns)?;
        self.check_account_lattice(&account)?;
        Ok(account)
    }

    // A status inquiry may concern a pure cancellation. It needs the
    // outstanding obligations but does not require a quoting lattice.
    pub(super) fn account_obligations(&self, now_ns: u64) -> Result<ControlAccountCut> {
        let obligations = self.execution_obligations()?;
        let reachable = self.reachable_inventory_from(Obligations::of(&obligations))?;
        let funded_account = if self.account_basis().is_some() {
            let health = self.marked(self.basis_at(now_ns)?)?;
            let (margin, price) = self.funded_margin_and_price_from(&health, Obligations::of(&obligations), None)?;
            Some((health, margin, price))
        } else {
            None
        };
        Ok(ControlAccountCut { depth: ExitDepth::default(), obligations, reachable, funded_account })
    }

    pub fn check_risk(&self, now: u64) -> Result<()> {
        let obligations = self.execution_obligations()?;
        self.model.as_ref().ok_or("Unknown: no installed model for live risk")?;
        let cut = self.risk_cut(now, ExitDepth::default())?;
        self.check_risk_at(&cut, now, Obligations::of(&obligations), self.active_orders().len()).map(|_| ())
    }

    /// The candidate-independent part of the risk gate at `now`: the
    /// mandate, the marked account and the funded-exposure base
    /// at the held position. Built once per decision; a candidate adds only
    /// its obligations (`check_risk_at`).
    pub(super) fn risk_cut(&self, now: u64, depth: ExitDepth) -> Result<RiskCut> {
        self.check_complete_mandate()?;
        self.risk_at_mark(depth, self.marked(self.healthy(now)?)?)
    }

    fn risk_at_mark(&self, depth: ExitDepth, health: AccountHealth) -> Result<RiskCut> {
        let base = self.funded_exposure_base(&depth, &health, self.ledger.position)?;
        Ok(RiskCut { health, base, depth })
    }

    /// One read of common maker evidence for all candidates. This proves
    /// official request limits without reserving or consuming live quota.
    pub(super) fn plan_risk_cut(&self, now: u64, depth: ExitDepth, marked: Option<AccountHealth>) -> Result<RiskCut> {
        self.authority_rate_gate(now).map_err(|reason| format!("Unknown: {reason}"))?;
        // Both callers consume the account built by control_account_cut at
        // this exact time. Dispatch obtains a fresh publication and account.
        self.check_complete_mandate()?;
        self.check_risk_feeds(now)?;
        self.risk_at_mark(depth, marked.ok_or("Unknown: missing reconciled account facts")?)
    }

    /// The risk gate on `obligations` with `active` own orders, from its
    /// cut: prefix exposure, funded margin, and the funded-exposure base
    /// with every obligation added (margin, the authorized
    /// stress loss). Reads obligations in place and shares reducing depth across candidates.
    pub(super) fn check_risk_at(&self, cut: &RiskCut, now: u64, obligations: Obligations<'_>, active: usize) -> Result<crate::control::select::FundingAudit> {
        let (reachable, gross) = self.check_prefix_exposure(now, obligations, active, None)?;
        self.check_booked_scope(reachable)?;
        let mut base = cut.base;
        let (funding, price) = self.funded_margin_and_price_from(&cut.health, obligations, Some(&mut base))?;
        base.check(self, cut, reachable, gross, funding, price)
    }

    pub(super) fn check_maker_send(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        let model = self.check_maker_commitment(intent, now_ns)?;
        let (side, ticks, lots) = match &intent.command.action {
            Action::Post { side, price, lots, .. } => (i64::from(*side), *price, *lots),
            Action::Amend { key, price, total_lots, .. } => {
                let order = &self.orders.get(&key.id).ok_or("unknown amend order")?.order;
                let lot = self.config.contract.units().lot;
                if order.filled % lot != 0 { return Err("fractional fill at amend".into()); }
                (order.side, *price, total_lots.checked_sub(order.filled / lot).ok_or("invalid amend size")?)
            }
            _ => return Err("expected maker action".into()),
        };
        let touch = self.external_touch()?;
        let s = usize::from(side < 0);
        let distance = if s == 0 { touch.bid_ticks.checked_sub(ticks) }
            else { ticks.checked_sub(touch.ask_ticks) };
        let d = distance.and_then(|v| usize::try_from(v).ok()).ok_or("outside joint ladder")?;
        let mut amend=[0,1].map(|side|self.execution.orders.values()
            .any(|o|o.remaining_lots>0 && usize::from(o.side<0)==side));
        amend[s]=matches!(intent.command.action,Action::Amend{..});
        let fair = self.project_fair_at(now_ns,Some(amend))?;
        let level = fair.ladder.get(d).ok_or("missing joint Hawkes level")?;
        if lots <= 0 { return Err("empty maker size".into()); }
        if !crate::control::fair::level_service(model, level, d, s)?.is_some_and(|(v, _)| v > 0.) {
            return Err("Unknown: missing target-level Hawkes service".into());
        }
        model.market.prehistory_cut_at(self.model_since_ns, now_ns)?;
        self.check_risk_feeds(now_ns)?;
        // Time can advance without a ledger event. Recheck every deadline,
        // order generation and execution condition, even on a funding hit.
        let quote = |funded: &BTreeMap<u64, OwnDisplay>| {
            self.check_model_available()?;
            self.quote_gate_for_model(&intent.command.action, &self.maker_market(now_ns), model,
                Some(Obligations::of(funded)))
        };
        if let Some(funded) = self.maker_funding.verified() {
            self.basis_at(now_ns)?;
            self.check_booked_scope(self.reachable_inventory_from(Obligations::of(funded))?)?;
            self.check_order_capacity(now_ns, self.active_orders().len().max(funded.len()))?;
            self.current_rate_authority(now_ns)?;
            return quote(funded);
        }
        let funded = self.fund_maker_obligations(now_ns)?;
        // Attempt changes request usage, never the installed limits or
        // reserve policy. Actual quota is charged by begin_command_attempt.
        self.authority_rate_gate(now_ns)?;
        quote(&funded)?;
        if let Some(cache) = &self.maker_funding.0 { let _ = cache.set(Arc::new(funded)); }
        Ok(())
    }

    fn fund_maker_obligations(&self, now_ns: u64) -> Result<BTreeMap<u64, OwnDisplay>> {
        let account = self.continuation_account(now_ns)?;
        let (health, funding, price) = account.funded_account
            .ok_or("Unknown: missing reconciled account facts")?;
        let cut = self.risk_at_mark(account.depth, health)?;
        let obligations = Obligations::of(&account.obligations);
        let (reachable, gross) = self.check_prefix_exposure(
            now_ns, obligations, self.active_orders().len(), Some(account.reachable))?;
        self.check_booked_scope(reachable)?;
        let mut base = cut.base;
        let mut sides = [false; 2];
        for (id, display) in obligations.iter() {
            let quantity = i64::try_from(display.size).map_err(|_| "obligation quantity overflow")?;
            self.add_exposure(&mut base, &mut sides, id, display, quantity)?;
        }
        base.check(self, &cut, reachable, gross, funding, price)?;
        Ok(account.obligations)
    }

    /// The candidate-independent part of the funded-exposure gate at one
    /// position: its margin, operating equity, the stress band
    /// and the held position's stress loss. Obligations are added one by
    /// one; the result equals evaluating them all in one pass.
    pub(super) fn funded_exposure_base(&self, depth: &ExitDepth, health: &AccountHealth, position: i64) -> Result<FundedExposureBase> {
        let mark = health.mark_price;
        let held = position.checked_abs().ok_or("position overflow")?;
        let position_notional = self.config.contract.notional(mark, held)?;
        let (own, needed) = self.position_margin(health, position_notional, depth)?;
        if own < needed {
            return Err("position equity below its margin requirement".into());
        }
        let wealth = health.equity;
        if wealth <= 0 {
            return Err("no reconciled operating equity".into());
        }
        if !self.position_confirmed || self.has_unsettled_terminal_reports()
            || self.safety.health.is_none()
            || self.ledger.missing_fees() != 0
        {
            return Err("Unknown: contingent loss requires reconciled inventory, orders and fees".into());
        }
        // The funded domain is priced at the reconciled Mark: no configured
        // price scenario widens it (solvency, margin tiers, exit liability
        // and pending duties carry the account's real risk).
        Ok(FundedExposureBase { wealth, marks: self.risk_marks(health)?, position, held, fill_loss: 0 })
    }

    /// The equity that margins the open position and what it must cover:
    /// an isolated position's own equity against maintenance, or (cross
    /// margin) the account equity against the margin requirement, each
    /// plus the safety exit liability of the held position at the Mark
    /// (`State::exit_liability`, slippage on the observed book). Err (Unknown) while that liability is not
    /// certifiable.
    pub(super) fn position_margin(&self, h: &AccountHealth, notional: i128, depth: &ExitDepth) -> Result<(i128, i128)> {
        let (equity, margin) = self.position_margin_without_exit(h, notional)?;
        let exit = depth.exit_cost(self, self.ledger.position, self.exit_reference(h, self.ledger.position)?)?;
        Ok((equity, margin.checked_add(exit).ok_or("margin reserve overflow")?))
    }

    /// `position_margin` before the exit liability.
    pub(super) fn position_margin_without_exit(&self, h: &AccountHealth, notional: i128) -> Result<(i128, i128)> {
        let contract = &self.config.contract;
        Ok(match h.position_equity {
            Some(own) => (own, crate::risk::maintenance(notional, &contract.maintenance)?),
            None => (h.equity, contract.margin_requirement(notional)?),
        })
    }
}
