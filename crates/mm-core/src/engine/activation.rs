use super::*;

impl State {
    /// Use the signed total and frozen instrument rules, never residual size.
    /// The same command may already be present in the dispatch cut.
    pub(super) fn check_passive_close(&self, id: u64, side: i8, price: i64, quantity: i64,
        obligations: Obligations<'_>) -> Result<()> {
        let side = i64::from(side);
        if !self.position_confirmed || side != -self.ledger.position.signum() || side == 0 {
            return Err("passive reduction requires opposing confirmed inventory".into());
        }
        let reserved = obligations.iter().filter(|(other, leg)| *other != id && leg.side == side)
            .try_fold(0_i128, |total, (_, leg)| total.checked_add(leg.size))
            .ok_or("passive reduction exposure overflow")?;
        let closing = i128::from(self.ledger.position.unsigned_abs()) - reserved;
        if i128::from(quantity) > closing ||
            i128::from(price) * closing >= self.config.contract.limits.min_notional_product_atoms {
            return Err("passive reduction no longer matches residual inventory".into());
        }
        Ok(())
    }

    /// Check the command against current capabilities, generation and limits.
    /// Return its resulting order and optional (new, old) amendment prices.
    /// The active count includes earlier posts in the same plan.
    /// generations, the order's command transition and the contract limits.
    /// A maker order's risk gate follows on the obligations it leaves. The
    /// one activation check of `activate_prechecked` and of the live
    /// decision's legal domain (`check_live_plan`).
    pub(super) fn activation(&self, command: &Command, now: u64, active: usize)
        -> Result<(ManagedOrder, Option<(i64, i64)>)>
    {
        // Both callers check expiry once, at the plan or intent boundary.
        let caps = &self.config.contract.capabilities;
        match &command.action {
            Action::Post {
                key,
                side,
                price,
                lots,
            } => {
                if !caps.post_only
                    || active >= self.venue_order_limit(now)
                    || self.orders.contains_key(&key.id)
                {
                    return Err("unsupported post or reused order identity".into());
                }
                let (price, quantity) = self.units(*price, *lots)?;
                if self.config.contract.maker_reduce_only(price, quantity)? {
                    let pending = self.execution_obligations()?;
                    self.check_passive_close(key.id, *side, price, quantity, Obligations::of(&pending))?;
                }
                Ok((ManagedOrder {
                    order: Order::new(i64::from(*side), quantity)?,
                    generation: key.generation,
                    price,
                    reduce_only: false,
                }, None))
            }
            Action::Cancel { key } => {
                if !caps.cancel {
                    return Err("cancel capability absent".into());
                }
                let mut order = self.orders.get(&key.id).ok_or("unknown cancel order")?.clone();
                if order.generation != key.generation {
                    return Err("stale cancel generation".into());
                }
                order.order.begin(Pending::Cancel)?;
                Ok((order, None))
            }
            Action::Amend {
                key,
                new_generation,
                price,
                total_lots,
            } => {
                if !caps.amend_loses_priority {
                    return Err("unsupported amendment semantics".into());
                }
                let (price, quantity) = self.units(*price, *total_lots)?;
                self.config.contract.limits.check(price, quantity, false)?;
                let mut order = self.orders.get(&key.id).ok_or("unknown amend order")?.clone();
                if self.config.contract.limits.below_notional(order.price, order.order.total) {
                    return Err("passive reduce-only must cancel before replacement".into());
                }
                if order.generation != key.generation || *new_generation <= key.generation {
                    return Err("stale amend generation".into());
                }
                order.order.begin(Pending::Amend {
                    new_total: quantity,
                })?;
                // Reserve both old and prospective price until definitive outcome.
                let previous = order.price;
                order.price = reserved_amend_price(previous, price);
                Ok((order, Some((price, previous))))
            }
            Action::Reduce { side, lots, limit } => {
                if self.orders.contains_key(&command.id) {
                    return Err("reduce identity reused".into());
                }
                let quantity = lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("reduce quantity overflow")?;
                self.check_reduce(command.id, *side, quantity)?;
                // Bookkeeping price of a market order; never sent to the venue.
                let mark = self.latest_mark().unwrap_or(0);
                let price = if let Some(limit) = limit {
                    if !caps.reduce_only_limit {
                        return Err("reduce-only limit unsupported".into());
                    }
                    let price = limit
                        .checked_mul(self.config.contract.units().tick)
                        .ok_or("reduce price overflow")?;
                    self.config.contract.limits.check(price, quantity, true)?;
                    price
                } else {
                    if !caps.reduce_only_market {
                        return Err("reduce-only market unsupported".into());
                    }
                    let rules = self
                        .config
                        .contract
                        .market_limits
                        .as_ref()
                        .ok_or("missing market rules")?;
                    if quantity < rules.min_quantity
                        || quantity > rules.max_quantity
                        || quantity % rules.units.lot != 0
                    {
                        return Err("reduce market quantity outside support".into());
                    }
                    mark
                };
                Ok((ManagedOrder {
                    order: Order::new(i64::from(*side), quantity)?,
                    generation: 0,
                    price,
                    reduce_only: true,
                }, None))
            }
        }
    }

    pub(super) fn activate_prechecked(&mut self, intent: &Intent, now: u64) -> Result<()> {
        if now >= intent.expires_ns { return Err("unsent command expired".into()); }
        let (order, amend) = self.activation(&intent.command, now, self.active_orders().len())?;
        match &intent.command.action {
            Action::Post { key, .. } => self.activate_maker_order(key.id, order, None, now)?,
            Action::Amend { key, .. } => {
                let (_, previous_price) = amend.ok_or("missing activated amend prices")?;
                self.activate_maker_order(key.id, order, Some((intent.command.id, previous_price)), now)?;
            }
            Action::Cancel { key } => {
                *self.orders.get_mut(&key.id).ok_or("unknown cancel order")? = order;
            }
            Action::Reduce { .. } => {
                self.orders.insert(intent.command.id, order);
                self.refresh_order_membership(intent.command.id);
            }
        }
        Ok(())
    }

    fn activate_maker_order(
        &mut self,
        order_id: u64,
        order: ManagedOrder,
        amendment: Option<(u64, i64)>,
        now: u64,
    ) -> Result<()> {
        let previous_amendment_price = if let Some((command_id, price)) = amendment {
            let intent = self.commands.get_mut(&command_id).ok_or("missing amendment intent")?;
            intent.previous_price.replace(price)
        } else {
            None
        };
        let previous_order = self.orders.insert(order_id, order);
        self.refresh_order_membership(order_id);
        // Risk reads tentative obligations directly. Local reservations
        // leave venue visibility unchanged until durable Attempt.
        if let Err(reason) = self.check_risk(now) {
            if let Some(previous) = previous_order {
                self.orders.insert(order_id, previous);
            } else {
                self.orders.remove(&order_id);
            }
            if let Some((command_id, _)) = amendment {
                self.commands.get_mut(&command_id).expect("amendment intent was staged").previous_price =
                    previous_amendment_price;
            }
            self.refresh_order_membership(order_id);
            return Err(reason);
        }
        Ok(())
    }
    /// A reduce-only order may only shrink confirmed inventory. It opposes
    /// the position, and together with every other own order on its side it
    /// cannot cross zero whichever of them fill. An own order on the other
    /// side blocks it: the two could match each other and no venue
    /// self-trade prevention is assumed.
    pub(super) fn check_reduce(&self, own_order: u64, side: i8, quantity: i64) -> Result<()> {
        if !self.position_confirmed {
            return Err("reduce requires a reconciled position".into());
        }
        let side = i64::from(side);
        if quantity <= 0 || side != -self.ledger.position.signum() {
            return Err("reduce does not oppose confirmed inventory".into());
        }
        let mut reserved = quantity;
        for (id, managed) in self.active_orders() {
            if *id == own_order {
                continue;
            }
            if managed.order.side != side {
                return Err("reduce could match an own resting order".into());
            }
            reserved = reserved
                .checked_add(managed.order.remaining_bound())
                .ok_or("reduce exposure overflow")?;
        }
        if reserved
            > self
                .ledger
                .position
                .checked_abs()
                .ok_or("position overflow")?
        {
            return Err("reduce exceeds confirmed inventory".into());
        }
        Ok(())
    }
    /// A prepared cancel, or a prepared reduce that the current position
    /// still admits. A reduce that a later trip or fill made unsafe waits for
    /// expiry instead of failing its send.
    /// Whether an attempted write (admitted, not yet handed to
    /// its socket) still passes, at `now_ns` and on this state, every check
    /// its `Event::Attempt` made: the intent unexpired under the same rules;
    /// a reduce still opposing confirmed inventory; a post or amend within
    /// the risk mandate on reconciled, usable facts, with the price band at the current book and mark, not crossing the
    /// current canonical book (post-only), with the independent health and
    /// deadman gate armed and margin covered. Nothing is reserved again.
    /// A cancel must still target the same live order generation.
    pub fn attempt_still_admissible(&self, command_id: u64, now_ns: u64) -> Result<()> {
        let intent = self
            .commands
            .get(&command_id)
            .ok_or("unknown attempted command")?;
        if intent.command.id != command_id || intent.status != CommandStatus::Attempted
            || now_ns >= intent.expires_ns
            || intent.rule_version != self.config.contract.identity.rules_version
        {
            return Err("stale or no longer attempted intent".into());
        }
        self.check_installation_flags(intent)?;
        let action = &intent.command.action;
        match action {
            Action::Cancel { .. } => return self.check_cancel_intent(intent, now_ns),
            Action::Reduce { side, lots, .. } => {
                let quantity = lots
                    .checked_mul(self.config.contract.units().lot)
                    .ok_or("reduce quantity overflow")?;
                return self.check_reduce(command_id, *side, quantity);
            }
            Action::Post { .. } | Action::Amend { .. } => {}
        }
        self.check_maker_send(intent, now_ns)?;
        let mut safety = self.safety.clone();
        safety.tick(now_ns / 1_000_000)?;
        if !safety.healthy(self.config.contract.identity.rules_version) || !safety.armed() {
            return Err("independent health/deadman gate is not armed".into());
        }
        Ok(())
    }
    // Native cumulative evidence may outrun individual fills. Never free
    // responsibility here, just avoid preparing or sending a stale cancel.
    pub(super) fn reported_full(&self, key: &OrderKey, total: i64) -> bool {
        self.terminal_reports.get(&key.id).is_some_and(|report|
            report.order == *key && report.total == total
                && report.filled == total && report.status == "FILLED")
    }

    fn check_cancel_target(&self, command: &Command) -> Result<&ManagedOrder> {
        let Action::Cancel { key } = &command.action else {
            return Err("cancel validation requires a pure cancel".into());
        };
        let order = self.orders.get(&key.id).ok_or("cancel target absent")?;
        if order.generation != key.generation
            || order.order.pending != Pending::Cancel
            || order.order.terminal
            || self.reported_full(key, order.order.total)
        {
            return Err("cancel target no longer matches its live generation".into());
        }
        Ok(order)
    }
    pub(super) fn check_cancel_intent(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        let order = self.check_cancel_target(&intent.command)?;
        self.check_prepared_working_cut(intent)?;
        if let Some(filled_at_decision) = intent.economic_cancel_filled {
            if order.order.filled != filled_at_decision {
                return Err("economic cancel target filled after valuation".into());
            }
            let certificate = intent.decision_certificate.as_ref()
                .ok_or("economic cancel lacks its publication certificate")?;
            let control = self.current_publication(now_ns)?;
            if now_ns >= certificate.expires_ns
                || control.sha256()? != certificate.basis_sha256
            {
                return Err("economic cancel publication is no longer applicable".into());
            }
        }
        Ok(())
    }
    /// Shared by the scheduler and the durable withdrawal event. A waiting
    /// child has no prepared order mutation to undo; exchange eligibility
    /// is checked upon activation, not against an unconfirmed predecessor.
    pub(super) fn unsent_maker_eligibility(&self, intent: &Intent, now_ns: u64) -> Result<()> {
        if intent.status == CommandStatus::Prepared {
            // A changed margin or exit book must retire the unsent intent
            // before Attempt. Attempt and socket admission still recheck it.
            self.check_maker_send(intent, now_ns)
        } else {
            self.check_maker_commitment(intent, now_ns).map_err(margin::MakerAdmission::reason)?;
            self.continuation_account(now_ns).map(|_| ())
        }
    }
    // Maker sends and economic cancels always validate the model binding
    // through publication_with_account before they can be admitted.
    pub(super) fn check_installation_flags(&self, intent: &Intent) -> Result<bool> {
        let maker = matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. });
        let needs_evidence = intent.economic_cancel_filled.is_some()
            || (maker && intent.decision_certificate.is_some());
        if (maker && !self.model_cuts_verified) || (needs_evidence && !self.control_cuts_verified) {
            return Err("command requires verified installation evidence".into());
        }
        Ok(needs_evidence)
    }
    pub(super) fn check_current_command_evidence(&self, intent: &Intent) -> Result<()> {
        let needs_evidence = self.check_installation_flags(intent)?;
        // Standalone scheduler checks may not read the publication.
        if needs_evidence && let (Some(model), Some(table)) = (&self.model,
            self.control.as_ref().and_then(|c| c.continuation.released.as_ref()))
        {
            table.validate_model_binding(model)?;
        }
        Ok(())
    }
    pub(super) fn check_maker_commitment(&self, intent: &Intent, now_ns: u64)
        -> std::result::Result<&Model, margin::MakerAdmission>
    {
        use margin::MakerAdmission::Withdraw;
        if intent.decision_certificate.is_none() || intent.prepared_working_cut.is_none() {
            return Err("maker missing prepared certificate or cut".into());
        }
        self.check_prepared_working_cut(intent).map_err(Withdraw)?;
        if self.model.is_none() { return Err(Withdraw("no installed model".into())); }
        let (certificate, model, deadline) = self.maker_review(intent)?;
        if now_ns < intent.created_ns { return Err("maker clock regression".into()); }
        if now_ns >= deadline {
            return Err(Withdraw("Maker attempt is outside its originating feedback review".into()));
        }
        self.check_model_contract(model)?;
        if certificate.model_sha256 != model.sha256()? {
            return Err(Withdraw("maker model superseded".into()));
        }
        if certificate.expires_ns < intent.expires_ns
        {
            return Err(
                "risk intent belongs to another model or exceeds its certified review"
                    .into(),
            );
        }
        if self.config.mandate.operating.is_none() {
            return Err("missing operating authorization".into());
        }
        // Revalidate the publication of the command's economic evidence.
        let (control, _) = self.publication_inputs(now_ns, false).map_err(Withdraw)?;
        if control.sha256()? != certificate.basis_sha256 {
            return Err(Withdraw("operating intent was decided under another control snapshot".into()));
        }
        Ok(model)
    }
}
