use super::*;

pub(super) enum MakerAdmission {
    Withdraw(String),
    Fault(String),
}

impl From<String> for MakerAdmission {
    fn from(reason: String) -> Self { Self::Fault(reason) }
}

impl From<&str> for MakerAdmission {
    fn from(reason: &str) -> Self { Self::Fault(reason.into()) }
}

impl MakerAdmission {
    pub(super) fn reason(self) -> String {
        match self { Self::Withdraw(reason) | Self::Fault(reason) => reason }
    }
}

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
    fn prepaid_order_margin(&self, health: &AccountHealth, obligations: Obligations<'_>) -> Result<(i128, &'static str)> {
        let Some(proof) = health.reserved_orders else { return Ok((0, "no bound reserve")) };
        let mut covered = 0i128;
        for (slot, member) in proof.sides.iter().enumerate() {
            let Some(bound) = member else { continue };
            // A same-price cut still creates a new generation. Its
            // max(old,new) display can equal the old one exactly. Apply the
            // same collateral rule here as after activation (Pending::Amend).
            if obligations.overlay.iter().any(|(id, _)| *id == bound.id) { return Ok((0, "amend overlay")); }
            let Some(current) = self.orders.get(&bound.id) else { return Ok((0, "order absent")) };
            let side = if slot == 0 { 1 } else { -1 };
            // A cancel cannot enlarge or reprice the confirmed order.
            // Do not release its obligation or bind new credit mid-cancel.
            if current.generation != bound.generation || current.price != bound.price {
                return Ok((0, "generation or price changed"));
            } else if !matches!(current.order.pending, Pending::None | Pending::Cancel) {
                return Ok((0, "unconfirmed order change"));
            } else if current.order.terminal != (obligations.retired == Some(bound.id))
                || current.reduce_only || current.order.side != side
                || current.order.total.checked_sub(current.order.filled) != Some(bound.remaining)
            {
                return Ok((0, "order state or remaining changed"));
            } else if !obligations.iter().any(|(id, d)| id == bound.id && d.side == side
                && d.size == i128::from(bound.remaining) && d.prices == OwnPrices::one(bound.price))
            {
                return Ok((0, "obligation differs"));
            }
            let principal = self.config.contract.opening_order_margin(
                self.ledger.position, side as i8, bound.remaining, bound.price.min(health.mark_price))?;
            covered = covered.checked_add(principal).ok_or("confirmed margin overflow")?;
        }
        Ok((covered.min(proof.amount), if covered == 0 { "no opening principal" } else { "bound reserve credited" }))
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
        (margin.prepaid, margin.credit_reason) = self.prepaid_order_margin(health, obligations)?;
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

    // Retain the whole reconciled pair for a hold-only check. At flat,
    // removing an unfilled leg leaves a subset of the pair's fill paths.
    // Keep charging both legs at current marks and exit depth. Never split
    // the frozen principal, increase free cash or expose it to admission.
    fn retired_sibling(&self, health: &AccountHealth, live: &BTreeMap<u64, OwnDisplay>)
        -> Option<(u64, OwnDisplay)>
    {
        if self.ledger.position != 0 || live.len() != 1 || self.active_orders().len() != 1
            || self.pending_commands().next().is_some() || self.has_unsettled_terminal_reports()
        { return None; }
        let (&id, display) = live.first_key_value()?;
        let slot = usize::from(display.side < 0);
        let proof = health.reserved_orders?;
        let survivor = proof.sides[slot]?;
        let retired = proof.sides[1 - slot]?;
        if id != survivor.id || retired.id == id
            || survivor.display(display.side, self.orders.get(&id)?, false)? != *display
        { return None; }
        Some((retired.id, retired.display(-display.side, self.orders.get(&retired.id)?, true)?))
    }

    pub fn check_risk(&self, now: u64) -> Result<()> {
        let mut obligations = self.execution_obligations()?;
        self.model.as_ref().ok_or("Unknown: no installed model for live risk")?;
        let cut = self.risk_cut(now, ExitDepth::default())?;
        let retired = self.retired_sibling(&cut.health, &obligations).map(|(id, display)| {
            obligations.insert(id, display);
            id
        });
        let review = Obligations { base: &obligations, overlay: &[], retired };
        self.check_risk_at(&cut, now, review, self.active_orders().len()).map(|_| ())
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
        self.funding_at(cut, now, obligations, active)?.require()
    }

    fn funding_at(&self, cut: &RiskCut, now: u64, obligations: Obligations<'_>, active: usize) -> Result<Funding<crate::control::select::FundingAudit>> {
        let (reachable, gross) = self.check_prefix_exposure(now, obligations, active, None)?;
        self.check_booked_scope(reachable)?;
        let mut base = cut.base;
        let (funding, price) = self.funded_margin_and_price_from(&cut.health, obligations, Some(&mut base))?;
        base.check(self, cut, reachable, gross, funding, price)
    }

    pub(super) fn check_maker_send(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        self.maker_admission(intent, now_ns, &mut None).map_err(MakerAdmission::reason)
    }

    fn maker_terms(&self,action:&Action) -> std::result::Result<(i64,i64,i64),MakerAdmission> {
        Ok(match action {
            Action::Post {
                side, price, lots, ..
            } => (i64::from(*side), *price, *lots),
            Action::Amend {
                key,
                price,
                total_lots,
                ..
            } => {
                let order = &self.orders.get(&key.id).ok_or("unknown amend order")?.order;
                let lot = self.config.contract.units().lot;
                if order.filled % lot != 0 {
                    return Err("fractional fill at amend".into());
                }
                (
                    order.side,
                    *price,
                    total_lots
                        .checked_sub(order.filled / lot)
                        .ok_or("invalid amend size")?,
                )
            }
            _ => return Err("expected maker action".into()),
        })
    }

    pub(super) fn maker_admission(
        &self, intent: &Intent, now_ns: u64,
        paired_target: &mut Option<(u64, u64, [crate::control::quote::Side; 2])>,
    )
        -> std::result::Result<(), MakerAdmission>
    {
        let refused = MakerAdmission::Withdraw;
        let model = self.check_maker_commitment(intent, now_ns)?;
        let (side,ticks,lots)=self.maker_terms(&intent.command.action)?;
        let s = usize::from(side < 0);
        let pricing = intent
            .decision_certificate
            .as_ref()
            .and_then(|c| c.pricing.as_ref())
            .ok_or("missing maker pricing certificate")?;
        if !pricing.check_planned[s] || pricing.amend[s] != matches!(intent.command.action, Action::Amend { .. })
        {
            return Err("mismatched maker operation".into());
        }
        if self.maker_valid_until_ns[s].is_none_or(|end| now_ns >= end) {
            return Err(refused("expired maker operation".into()));
        }
        // One immutable economic cut per Attempt. A peer can consume the
        // projection only inside this reducer, with reciprocal working cuts
        // and the same certificate. The request debit is still sequential.
        let peer = intent.prepared_working_cut.as_ref().and_then(|cut| cut.peer);
        let sides = if let Some((head, id, sides)) = paired_target.take()
            && id == intent.command.id && peer == Some(head)
        {
            sides
        } else {
            // Reconstruct only the unsent local mutations on a private view.
            // The authoritative state below still funds every live liability.
            let mut view=self.clone();
            let mut signed=[None;2];
            for id in [Some(intent.command.id),peer].into_iter().flatten() {
                let local=view.commands.get_mut(&id).ok_or("missing dispatch peer")?;
                if local.sent_ns.is_some() || local.status==CommandStatus::Confirmed {
                    if id==intent.command.id {return Err("maker already handed off".into());}
                    continue;
                }
                if !matches!(local.status,CommandStatus::Prepared|CommandStatus::Attempted)
                    || local.decision_certificate!=intent.decision_certificate {
                    return Err(refused("maker preparation changed".into()));
                }
                if matches!(local.command.action, Action::Post{..}|Action::Amend{..}) {
                    let (dir,_,n)=self.maker_terms(&local.command.action)?;
                    if n<=0 || signed[usize::from(dir<0)].replace(n).is_some() {
                        return Err(refused("inconsistent signed maker blocks".into()));
                    }
                }
                let order=view.orders.get_mut(&Self::command_order_id(&local.command))
                    .ok_or("missing prepared generation")?;
                order.order.reject_command()?;
                if let Some(price)=local.previous_price {order.price=price;}
                local.status=CommandStatus::Abandoned;
            }
            view.pending_command_index.take();
            view.order_indexes.take();
            view.own_displayed.take();
            view.invalidate_decision_inputs();
            view.execution_inputs=None;
            view.refresh_execution(false)?;
            // The private rollback also changes external depth attribution.
            view.refresh_market().map_err(refused)?;
            let account=view.control_account_cut(now_ns).map_err(refused)?;
            let market=view.market.as_deref().ok_or("missing current market")?;
            let control=view.control.as_ref().ok_or("missing active control")?;
            let (mut inputs,_)=view.control_inputs_for_model(model,market,now_ns,&account,None).map_err(refused)?;
            if inputs.reduction_outstanding || inputs.unallocated.as_ref().map_err(Clone::clone)?!=&[0,0] {
                return Err(refused("unsettled exposure before maker dispatch".into()));
            }
            let hard = Self::economic_review_deadline(control, inputs.funding_review_limit_ns);
            // Never invent an unsigned new peer during dispatch. Its future
            // exit service is independent of its present permission to enter.
            let r = 1 - s;
            if !pricing.check_planned[r] && !inputs.orders.iter().any(|o|
                o.remaining_lots > 0 && usize::from(o.side < 0) == r) {
                inputs.entry[r] = false;
            }
            let target = crate::control::select::current_target(
                &inputs, model, &control.continuation, pricing.planned_prices, signed,
            ).map_err(&refused)?;
            let cancel = target.fair.timing.iter().find(|t| t.operation==1).ok_or("missing cancel timing")?;
            if hard.saturating_sub(now_ns) <= pricing.cancel_ns.max(cancel.last_ns) {
                return Err(refused("withdrawal exceeds remaining authorization".into()));
            }
            *paired_target = peer.map(|id| (intent.command.id, id, target.sides));
            target.sides
        };
        if ticks!=pricing.planned_prices[s] || lots<=0 {
            return Err("maker price or quantity changed".into());
        }
        // A more passive price also changes the service row. Never validate
        // quantity at a different price or accept an unavailable opposite exit.
        if !sides[s].covers(crate::control::quote::Side::Quote { price: ticks, lots }) {
            return Err(refused("maker outside current joint target".into()));
        }
        model
            .market
            .prehistory_cut_at(self.model_since_ns, now_ns)?;
        self.check_risk_feeds(now_ns).map_err(refused)?;
        // Time can advance without a ledger event. Recheck every deadline,
        // order generation and execution condition, even on a funding hit.
        let quote = |funded: &BTreeMap<u64, OwnDisplay>| {
            self.check_model_available().map_err(refused)?;
            self.quote_gate(
                &intent.command.action,
                &self.maker_market(now_ns),
                Obligations::of(funded),
            ).map_err(&refused)
        };
        if let Some(funded) = self.maker_funding.verified() {
            self.basis_at(now_ns).map_err(refused)?;
            self.check_booked_scope(self.reachable_inventory_from(Obligations::of(funded))?)?;
            self.check_order_capacity(now_ns, self.active_orders().len().max(funded.len())).map_err(refused)?;
            self.current_rate_authority(now_ns).map_err(refused)?;
            return quote(funded);
        }
        let funded = self.fund_maker_obligations(now_ns)?;
        // Attempt changes request usage, never the installed limits or
        // reserve policy. Actual quota is charged by begin_command_attempt.
        self.authority_rate_gate(now_ns).map_err(refused)?;
        quote(&funded)?;
        if let Some(cache) = &self.maker_funding.0 {
            let _ = cache.set(Arc::new(funded));
        }
        Ok(())
    }

    fn fund_maker_obligations(&self, now_ns: u64) -> Result<BTreeMap<u64, OwnDisplay>> {
        let account = self.continuation_account(now_ns)?;
        let (health, funding, price) = account
            .funded_account
            .ok_or("Unknown: missing reconciled account facts")?;
        let cut = self.risk_at_mark(account.depth, health)?;
        let obligations = Obligations::of(&account.obligations);
        let (reachable, gross) = self.check_prefix_exposure(
            now_ns,
            obligations,
            self.active_orders().len(),
            Some(account.reachable),
        )?;
        self.check_booked_scope(reachable)?;
        let mut base = cut.base;
        let mut sides = [false; 2];
        for (id, display) in obligations.iter() {
            let quantity =
                i64::try_from(display.size).map_err(|_| "obligation quantity overflow")?;
            self.add_exposure(&mut base, &mut sides, id, display, quantity)?;
        }
        base.check(self, &cut, reachable, gross, funding, price)?.require()?;
        Ok(account.obligations)
    }

    /// The candidate-independent part of the funded-exposure gate at one
    /// position: its margin, operating equity, the stress band
    /// and the held position's stress loss. Obligations are added one by
    /// one; the result equals evaluating them all in one pass.
    pub(super) fn funded_exposure_base(
        &self,
        depth: &ExitDepth,
        health: &AccountHealth,
        position: i64,
    ) -> Result<FundedExposureBase> {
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
        if !self.position_confirmed
            || self.has_unsettled_terminal_reports()
            || self.safety.health.is_none()
            || self.ledger.missing_fees() != 0
        {
            return Err(
                "Unknown: contingent loss requires reconciled inventory, orders and fees".into(),
            );
        }
        // The funded domain is priced at the reconciled Mark: no configured
        // price scenario widens it (solvency, margin tiers, exit liability
        // and pending duties carry the account's real risk).
        Ok(FundedExposureBase {
            wealth,
            marks: self.risk_marks(health)?,
            position,
            held,
            fill_loss: 0,
            transfer_price: [health.mark_price; 2],
            fill_loss_per_atom: [0; 2],
        })
    }

    /// The equity that margins the open position and what it must cover:
    /// an isolated position's own equity against maintenance, or (cross
    /// margin) the account equity against the margin requirement, each
    /// plus the safety exit liability of the held position at the Mark
    /// (`State::exit_liability`, slippage on the observed book). Err (Unknown) while that liability is not
    /// certifiable.
    pub(super) fn position_margin(
        &self,
        h: &AccountHealth,
        notional: i128,
        depth: &ExitDepth,
    ) -> Result<(i128, i128)> {
        let (equity, margin) = self.position_margin_without_exit(h, notional)?;
        let exit = depth.exit_cost(
            self,
            self.ledger.position,
            self.exit_reference(h, self.ledger.position)?,
        )?;
        Ok((
            equity,
            margin.checked_add(exit).ok_or("margin reserve overflow")?,
        ))
    }

    /// `position_margin` before the exit liability.
    pub(super) fn position_margin_without_exit(
        &self,
        h: &AccountHealth,
        notional: i128,
    ) -> Result<(i128, i128)> {
        let contract = &self.config.contract;
        Ok(match h.position_equity {
            Some(own) => (
                own,
                crate::risk::maintenance(notional, &contract.maintenance)?,
            ),
            None => (h.equity, contract.margin_requirement(notional)?),
        })
    }
}


impl AccountMargin {
    // Lower bound on the number of lots a rejected expansion must lose.
    // At distance d, R >= r - k*d and exit >= e - slope*d. Invert both
    // principal inequalities in money atoms, without rounding the slope.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn principal_drop(&self, contract: &Contract, price: i64,
        gross: i64, endpoint: i64, exit: i128, previous: i128, held_exit: i128) -> Option<i64> {
        let lot = contract.units().lot;
        let unit = contract.notional(price, lot).ok()?;
        let (num, leverage) = contract.initial_margin_rate();
        let slope = exit.checked_sub(previous)?;
        if num != 1 || leverage <= 0 || slope < 0 { return None; }
        let double = i128::from(endpoint) * 2;
        let (r, k) = if double > i128::from(gross) { (double, 2) } else { (i128::from(gross), 1) };
        let marginal = unit.checked_mul(k)?.checked_add(slope.checked_mul(leverage)?)?;
        let deficit = |lots: i128, cash: i128| {
            let budget = cash.checked_sub(exit)?.checked_mul(leverage)?;
            lots.checked_mul(unit)?.checked_sub(budget)
        };
        let total = deficit(r, self.equity)?;
        let free = self.free_margin.checked_add(self.prepaid)?.checked_add(held_exit)?;
        let incremental = deficit(r - i128::from(self.held_atoms / lot), free)?;
        let gap = total.max(incremental).max(0);
        i64::try_from(gap / marginal + i128::from(gap % marginal != 0)).ok()
    }

    // Necessary bound on reserved lots. Invert ceil(notional/leverage)
    // and the exclusive venue tier cap, never round money through f64.
    pub(super) fn reserve_limit(&self, contract: &Contract, price: i64, exit: i128, held_exit: i128) -> Option<i64> {
        let lot = contract.units().lot;
        let unit = contract.notional(price, lot).ok()?;
        let (num, leverage) = contract.initial_margin_rate();
        if unit <= 0 || num != 1 || leverage <= 0 { return None; }
        let ceiling = i128::from(i64::MAX / lot).min(
            contract.maintenance.last()?.cap.checked_sub(1)? / unit);
        let lots = |cash: i128| {
            let notional = cash.max(0).saturating_mul(leverage);
            // In tier b, ceil(N*r/d) - cumulative <= cash iff
            // N*r <= (cash+cumulative)*d. Saturation only relaxes
            // this inverse when the forward product overflows.
            for b in contract.maintenance.iter().rev() {
                if b.floor > notional { continue; }
                let mut cap = notional.min(b.cap - 1);
                if b.rate_numerator > 0 {
                    let budget = cash.saturating_add(b.cumulative).saturating_mul(b.rate_denominator);
                    cap = cap.min(budget / b.rate_numerator);
                }
                if cap >= b.floor { return cap / unit; }
            }
            0
        };
        let free = self.free_margin.checked_sub((exit - held_exit).max(0))?;
        if free < 0 || self.equity < exit { return None; }
        let equity = self.equity - exit;
        let credit = free.saturating_add(self.prepaid);
        let total = ceiling.min(lots(equity));
        if credit >= equity { return i64::try_from(total).ok(); }
        let paid = lots(credit).saturating_add(i128::from(self.held_atoms / lot));
        i64::try_from(total.min(paid)).ok()
    }
}

// Fixed prices and generations. Reuse one sweep prefix across the entire
// integer projection. A cancel never frees principal before acknowledgement.
impl QuoteFunding<'_> {
    // Necessary principal bound for a fixed set of active sides. Ignore
    // fill/exit losses and allow all confirmed credit here. The full
    // admission check still prices amendments and verifies that credit.
    pub(crate) fn ray_limit(&self, prices: [i64; 2], base: [i64; 2], delta: [i64; 2]) -> Option<i64> {
        let health = self.health.as_ref()?;
        let contract = &self.state.config.contract;
        let position = self.state.ledger.position;
        let mut margin = AccountMargin::at_position(health, position);
        margin.prepaid = health.reserved_orders.as_ref().map_or(0, |proof| proof.amount);
        let lot = contract.units().lot;
        if position % lot != 0 { return None; }
        let mut price = health.mark_price.max(self.state.risk_marks(health).ok()?[1]);
        let mut old = [0i64; 2];
        for display in self.obligations.values() {
            let side = usize::from(display.side < 0);
            let size = i64::try_from(display.size).ok()?;
            if size < 0 || size % lot != 0 { return None; }
            old[side] = old[side].checked_add(size / lot)?;
            price = price.max(display.prices.iter().max()?);
        }
        for s in 0..2 {
            if base[s] > 0 { price = price.max(self.state.units(prices[s], 0).ok()?.0); }
        }
        let limit = margin.reserve_limit(contract, price, 0, 0)?;
        let held = position / lot;
        let held_abs = held.checked_abs()?;
        let span = delta[0].max(delta[1]);
        // One component advances by exactly step. Thus their sum grows
        // by floor(step * (d0+d1) / span), with no rounding ambiguity.
        let last = |room: i64, slope: i128| {
            if room < 0 { return 0; }
            if slope == 0 { return span; }
            (((i128::from(room)+1)*i128::from(span)-1)/slope).min(i128::from(span)) as i64
        };
        let room = limit.saturating_sub(held_abs).saturating_sub(base[0]).saturating_sub(base[1]);
        let mut bound = last(room, i128::from(delta[0])+i128::from(delta[1]));
        for s in 0..2 {
            let start = if s == 0 { held } else { -held };
            // An amendment reserves max(old, requested). The sum of
            // two maxima is the maximum of the four pairwise sums.
            // The old/old term is constant, the new/new term is above.
            let mixed = limit.saturating_sub(held_abs).saturating_sub(old[1-s])
                .saturating_sub(base[s]);
            let cap = (limit/2).saturating_sub(start).saturating_sub(base[s]);
            bound = bound.min(last(cap.min(mixed), i128::from(delta[s])));
        }
        // The gross and doubled endpoint inequalities apply only to
        // expanding paths. Preserve the entire single-side path to flat.
        let close = usize::from(held > 0);
        if base[1-close] == 0 && delta[1-close] == 0 && old[1-close] == 0
            && old[close] <= held_abs {
            bound = bound.max(last(held_abs-base[close], i128::from(delta[close])));
        }
        Some(bound)
    }

    pub(crate) fn capacity(&self, now: u64, first_id: u64, prices: [i64; 2],
        ids: [Option<u64>; 2]) -> Result<impl Fn([i64; 2]) -> Result<bool> + '_> {
        let state = self.state;
        let cut = state.risk_at_mark(self.depth.clone(),
            self.health.clone().ok_or("Unknown: missing reconciled account facts")?)?;
        let count = state.active_orders().len();
        let order_limit = state.venue_order_limit(now);
        Ok(move |lots: [i64; 2]| {
            // At most one executable target per side. Only the populated
            // prefix is visible to the account and risk checks.
            let mut overlay = [(0u64, OwnDisplay { side: 1, prices: OwnPrices::one(0), size: 0 }); 2];
            let mut used = 0;
            let mut posts = 0;
            for s in 0..2 {
                if lots[s] == 0 { continue; }
                let (price, quantity) = state.units(prices[s], lots[s])?;
                let (id, mut display) = if let Some(id) = ids[s] {
                    (id, *self.obligations.get(&id).ok_or("missing amend obligation")?)
                } else {
                    let id = first_id.checked_add(posts).ok_or("order id overflow")?;
                    posts += 1;
                    (id, OwnDisplay { side: [1,-1][s], prices: OwnPrices::one(price), size: 0 })
                };
                display.size = display.size.max(i128::from(quantity));
                display.prices.insert(price)?;
                overlay[used] = (id, display);
                used += 1;
            }
            let active = count + posts as usize;
            let obligations = Obligations { base: &self.obligations, overlay: &overlay[..used], retired: None };
            if active.max(obligations.len()) > order_limit { return Ok(false); }
            Ok(matches!(state.funding_at(&cut, now, obligations, active)?, Funding::Funded(_)))
        })
    }
}

impl ReservedGeneration {
    fn display(self, side: i64, current: &ManagedOrder, terminal: bool) -> Option<OwnDisplay> {
        let order = &current.order;
        (self.remaining > 0 && !current.reduce_only && self.generation == current.generation
            && self.price == current.price && order.side == side && order.terminal == terminal
            && order.pending == Pending::None && order.total.checked_sub(order.filled)? == self.remaining)
            .then_some(OwnDisplay { side, size: self.remaining.into(), prices: OwnPrices::one(self.price) })
    }
}

#[test]
fn retired_leg_requires_exact_unfilled_generation() {
    let bound = ReservedGeneration { id: 4, generation: 2, price: 70, remaining: 10 };
    let mut leg = ManagedOrder { order: Order::new(-1, 10).unwrap(), generation: 2, price: 70, reduce_only: false };
    leg.order.pending = Pending::None;
    assert!(bound.display(-1, &leg, false).is_some());
    assert!(bound.display(-1, &leg, true).is_none());
    leg.order.terminal = true;
    assert_eq!(bound.display(-1, &leg, true).unwrap().size, 10);
    assert!(bound.display(1, &leg, true).is_none());
    leg.generation += 1;
    assert!(bound.display(-1, &leg, true).is_none());
    leg.generation -= 1;
    leg.order.filled = 1;
    assert!(bound.display(-1, &leg, true).is_none());
}
