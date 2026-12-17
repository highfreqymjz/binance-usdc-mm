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
        };
        let s = usize::from(side < 0);
        let pricing = intent
            .decision_certificate
            .as_ref()
            .and_then(|c| c.pricing.as_ref())
            .ok_or("missing maker pricing certificate")?;
        if pricing.amend[s] != matches!(intent.command.action, Action::Amend { .. })
            || self.maker_valid_until_ns[s]
                .is_none_or(|end| end.saturating_sub(now_ns) <= pricing.cancel_ns)
        {
            return Err("expired or mismatched maker operation".into());
        }
        let (_, _, (funding, _)) = self.current_inventory_funding(now_ns)?;
        let c = &self
            .control
            .as_ref()
            .ok_or("missing active control")?
            .continuation;
        let limit = c
            .operating_end_ns
            .saturating_sub(c.table_ns(now_ns))
            .min(funding.saturating_sub(now_ns).saturating_sub(1));
        let feedback = self
            .realized
            .feedback
            .for_basis(&model.market_basis_sha256()?);
        let check = |touch: &Touch, fair: crate::control::fair::Fair| -> Result<()> {
            let distance = if s == 0 {
                touch.bid_ticks.checked_sub(ticks)
            } else {
                ticks.checked_sub(touch.ask_ticks)
            };
            let d = distance.ok_or("distance overflow")?;

            if fair.horizon_ns != pricing.horizon_ns
                || fair.excitation_dominant != pricing.endogenous
            {
                return Err("maker pricing horizon or regime changed".into());
            }
            let (width, factor) = crate::control::risk::dispatch_risk(
                &fair,
                (touch.ask_ticks - touch.bid_ticks) as f64 * 0.5,
                &feedback,
                now_ns,
                s,
                f64::from_bits(pricing.inventory_width_bits[s]),
            )?;
            let widening = (width - f64::from_bits(pricing.half_width_bits[s]))
                .max(fair.uncertainty_ticks - f64::from_bits(pricing.uncertainty_bits))
                .max(0.);
            let boundary = f64::from_bits(pricing.boundary_bits[s])
                + (fair.price - f64::from_bits(pricing.fair_bits))
                - side as f64 * widening;
            if !boundary.is_finite() || (ticks as f64 - boundary.round()) * side as f64 > 0. {
                return Err("maker price exceeds current risk boundary".into());
            }

            if lots <= 0 {
                return Err("empty maker size".into());
            }
            let service = |row: &crate::control::fair::LevelForecast, side: usize| -> Result<f64> {
                row.service[side]
                    .filter(|v| v.is_finite() && *v > 0.)
                    .ok_or_else(|| "missing identified target-level Hawkes service".into())
            };
            let depth = |row: &crate::control::fair::LevelForecast, side: usize| -> Result<f64> {
                let start =
                    pricing.external_depth_lots[side].ok_or("missing certified external depth")?;
                let ahead = start as f64 + row.lag_increase[side] - row.lag_decrease[side];
                if !(ahead.is_finite() && ahead >= 0.) {
                    return Err("invalid projected maker depth".into());
                }
                Ok(ahead)
            };
            let (flow, capacity) = if d < 0 {
                self.market
                    .as_deref()
                    .and_then(|m| {
                        m.inside
                            .estimate(s, touch.spread_ticks(), -d, &fair.entry_windows[s])
                    })
                    .ok_or("missing inside improvement evidence")?
            } else {
                let level = fair
                    .ladder
                    .get(d as usize)
                    .ok_or("missing joint Hawkes level")?;
                (service(level, s)?, depth(level, s)?)
            };
            let minimum = self.config.contract.minimum_post_lots(
                ticks
                    .checked_mul(self.config.contract.units().tick)
                    .ok_or("maker price overflow")?,
            )?;
            let volume_factor = f64::from_bits(pricing.volume_factor_bits[s])
                .min(factor * f64::from_bits(pricing.inventory_factor_bits[s]));
            if ticks != pricing.planned_prices[s]
                || !volume_factor.is_finite()
                || (d < 0 && flow * volume_factor < lots as f64)
                || (fair.startup[s] && lots > minimum)
                || crate::control::quote::display_lots(flow, capacity, volume_factor, minimum)
                    < lots
            {
                return Err("maker size exceeds current risk-adjusted service".into());
            }
            let other = pricing.other_exposure_lots[s];
            let added = lots.saturating_sub(other.saturating_neg().max(0));
            if added > 0 && pricing.external_cases.is_some() {
                return Err("ambiguous quote adds exposure".into());
            }
            if added > 0 {
                let r = 1 - s;
                let previous = pricing.previous_ticks[r];
                let observed =
                    f64::from_bits(pricing.observed_ahead_bits[s].ok_or("missing reverse rank")?);
                for planned in [false, true] {
                    if planned && !pricing.check_planned[r] {
                        continue;
                    }

                    let index = if !planned && previous.is_none() {
                        0 // The current external touch, with no own resting order.
                    } else {
                        let opposite = if planned {
                            pricing.planned_prices[r]
                        } else {
                            previous.ok_or("missing reverse generation")?
                        };
                        let distance = if r == 0 {
                            touch.bid_ticks.checked_sub(opposite)
                        } else {
                            opposite.checked_sub(touch.ask_ticks)
                        };
                        distance
                            .and_then(|v| usize::try_from(v).ok())
                            .ok_or("reverse price outside ladder")?
                    };
                    let row = fair.ladder.get(index).ok_or("missing reverse ladder")?;
                    let reverse = row
                        .exit_volume(r, planned)
                        .ok_or("missing reverse integral")?;
                    let ahead = if planned { depth(row, r)? } else { observed };
                    let clear = reverse - ahead;
                    if !clear.is_finite()
                        || reverse.floor() < added as f64
                        || clear.floor() < other.saturating_add(lots) as f64
                    {
                        return Err("reverse release no longer covers maker exposure".into());
                    }
                }
            }
            Ok(())
        };
        if let Some(approved) = pricing.external_cases {
            self.public_cut_until(now_ns)?;
            let displays = crate::control::market::Displays::new(
                &self.book,
                self.own_displayed_bounds()?,
                self.own_displayed_certain()?,
            )?;
            if displays.count > approved || displays.affected[s] {
                return Err("external uncertainty changed before dispatch".into());
            }
            let mark = self.official_mark.as_ref().ok_or("missing official mark")?;
            let m = self
                .market
                .as_deref()
                .filter(|m| m.degraded.is_none())
                .ok_or("market degraded")?;
            let memory = Self::decayed_memory(model, m, now_ns)?;
            for j in 0..displays.count {
                let (t, features) = displays.at(j, &model.market, mark)?;
                self.check_touch_support(model, &t, None)?;
                let mid = (t.bid_ticks as f64 + t.ask_ticks as f64) * 0.5;
                check(
                    &t,
                    crate::control::fair::projection(
                        model,
                        mid,
                        &memory,
                        &features,
                        &m.calibration,
                        Some(pricing.amend),
                        limit,
                    )?,
                )?;
            }
        } else {
            check(
                &self.external_touch()?,
                self.project_fair_until(now_ns, Some(pricing.amend), limit)?,
            )?;
        }
        model
            .market
            .prehistory_cut_at(self.model_since_ns, now_ns)?;
        self.check_risk_feeds(now_ns)?;
        // Time can advance without a ledger event. Recheck every deadline,
        // order generation and execution condition, even on a funding hit.
        let quote = |funded: &BTreeMap<u64, OwnDisplay>| {
            self.check_model_available()?;
            self.quote_gate_for_model(
                &intent.command.action,
                &self.maker_market(now_ns),
                model,
                Some(Obligations::of(funded)),
            )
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
        base.check(self, &cut, reachable, gross, funding, price)?;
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
