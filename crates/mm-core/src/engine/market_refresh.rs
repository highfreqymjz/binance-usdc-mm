use super::*;

impl State {
    /// `MarketState::apply` at the committed facts: the covariates from the
    /// canonical book without own displayed quantity, or the reason the
    /// coordinates cannot support new risk. Recomputed only when one of its
    /// inputs changed (`MarketInputs`). Trades excite the memory where they
    /// are applied (`Event::PublicTrade`); its decay is analytic, so each
    /// consumer advances a copy to its own clock and the state is not
    /// decayed at every frame.
    pub(super) fn refresh_market(&mut self) -> Result<()> {
        let Some(model) = self.model.clone().filter(|_| {
            self.market.is_some() && self.model_unavailable.is_none()
        }) else {
            self.market_inputs = None;
            return Ok(());
        };
        let own = self.own_displayed_index()?;
        let inputs = MarketInputs {
            own_displayed: Arc::clone(&own.totals),
            certain: Arc::clone(&own.certain),
            book: self.book.clone(),
            gap: self.has_model_input_gap() || self.has_depth_gap(),
            model,
        };
        let market = self.market.as_ref().ok_or("market state missing")?;
        if market.degraded.is_none()
            && self.market_inputs.as_ref().is_some_and(|last| last.same(&inputs))
        {
            return Ok(());
        }
        let market = Arc::make_mut(self.market.as_mut().ok_or("market state missing")?);
        if inputs.book.invalid.is_some() {
            market.degrade("canonical book invalid");
        } else if inputs.gap {
            market.degrade("identified public trade history or depth gap");
        } else {
            market.observe_book(&inputs.model.market, &inputs.book, &inputs.own_displayed, &inputs.certain)?;
        }
        self.market_inputs = Some(inputs);
        Ok(())
    }
    /// Public price coordinates do not need a margin mark or an account.
    pub(super) fn public_cut_until(&self,now:u64)->Result<u64>{
        self.check_model_available()?;
        let depth_until = self.current_depth_until_ns(now).ok_or("external depth expired")?;
        let ticker = self.current_book_ticker(now)?.ok_or("public BBO expired")?;
        let ttl = self.config.safety_policy.health_ttl_ms.checked_mul(1_000_000)
            .ok_or("public health TTL overflow")?;
        let until = depth_until.min(ticker.receive_ns.saturating_add(ttl));
        if self.has_depth_gap() {
            return Err("public depth stream gap".into());
        }
        let evidence=self.depth_evidence(now);
        if !evidence.book_matches() {
            return Err(evidence.reason().into());
        }
        Ok(until)
    }
    pub(super) fn public_mid(&self,now:u64)->Result<(f64,u64)>{
        let until=self.public_cut_until(now)?;
        let own = self.own_displayed_index()?;
        let coverage = self.book.coverage.as_ref().ok_or("no public coverage")?;
        let units = self.config.contract.units();
        if units.tick <= 0 || units.lot <= 0 { return Err("invalid market units".into()); }
        let bounds = |display: &BTreeMap<(i64,i64),i128>| -> Result<(i64,i64)> {
            let available = |side, p, q:i64| i128::from(q) - display.get(&(side,p)).copied().unwrap_or(0)
                >= i128::from(units.lot);
            let bid = self.book.bids.iter().rev().take_while(|(p,_)| **p >= coverage.bid_floor)
                .find_map(|(&p,&q)| available(1,p,q).then_some(p)).ok_or("no external bid")?;
            let ask = self.book.asks.iter().take_while(|(p,_)| **p <= coverage.ask_ceiling)
                .find_map(|(&p,&q)| available(-1,p,q).then_some(p)).ok_or("no external ask")?;
            if bid <= 0 || bid >= ask || bid % units.tick != 0 || ask % units.tick != 0 {
                return Err("invalid external price grid".into());
            }
            Ok((bid/units.tick,ask/units.tick))
        };
        let pair = bounds(&own.totals)?;
        if own.totals != own.certain && bounds(&own.certain)? != pair {
            return Err("ambiguous external mid".into());
        }
        Ok(((pair.0 as f64+pair.1 as f64)*0.5,until))
    }

    pub fn public_fair_at(&self, now:u64) -> Result<crate::control::fair::Fair> {
        let model=self.model.as_deref().filter(|_|self.model_unavailable.is_none()).ok_or("market model unavailable")?;
        let (mid,_)=self.public_mid(now)?;
        let m=self.market.as_deref().filter(|m|m.degraded.is_none()).ok_or("market degraded")?;
        let memory=Self::decayed_memory(model,m,now)?;
        crate::control::fair::Projection::new(model).projection(mid,&memory,m.features.as_deref().ok_or("missing market features")?,
            &m.calibration,None,u64::MAX).map(|(fair,_)|fair)
    }

    pub(super) fn ahead_mid_label(&self, now: u64) -> Option<(f64, u64)> {
        self.check_model_available().ok()?;
        let evidence = self.depth_evidence(now);
        if self.has_depth_gap() || !evidence.usable() || evidence.book_matches()
            || !evidence.sweep_touch(0) || !evidence.sweep_touch(1) { return None; }
        let t = self.current_book_ticker(now).ok()??;
        let u = self.config.contract.units();
        let own = self.own_displayed_index().ok()?;
        for (side,price,quantity) in [(1,t.bid,t.bid_quantity),(-1,t.ask,t.ask_quantity)] {
            let displayed = own.totals.get(&(side,price)).copied().unwrap_or(0);
            if u.tick <= 0 || price % u.tick != 0 || i128::from(quantity)-displayed < i128::from(u.lot) {
                return None;
            }
        }
        let ttl = self.config.safety_policy.health_ttl_ms.checked_mul(1_000_000)?;
        let until = self.current_depth_until_ns(now)?.min(t.receive_ns.checked_add(ttl)?);
        (until > now).then_some(((t.bid as f64 + t.ask as f64) / (2. * u.tick as f64), until))
    }

    /// Run after transport health advances, even on trades without an L2 change.
    pub(super) fn observe_public_fair(&mut self) {
        let now=self.clock_ns;
        let Some(m) = self.market.as_mut() else { return };
        let market = Arc::make_mut(m);
        let mut evaluation = std::mem::take(&mut market.evaluation);
        let mut calibration = std::mem::take(&mut market.calibration);
        let previous = calibration.horizons().to_vec();
        if let (Some(model), Some(m)) = (self.model.as_deref(), self.market.as_deref())
            && m.degraded.is_none()
            && let Ok((mid, until)) = self.public_mid(now)
        {
            // The two consumers share this exact cut. Neither forces a
            // decay on events where both have only outstanding windows.
            let decayed = std::cell::OnceCell::new();
            let memory = || decayed.get_or_init(|| Self::decayed_memory(model, m, now))
                .as_deref().map_err(Clone::clone);
            let features = m.features.as_deref();
            calibration.advance_labels(now, mid, until, features.and_then(|z| z.get(1)).copied());
            let update = features.ok_or_else(|| "missing market features".to_owned())
                .and_then(|z| calibration.observe(model, now, mid, until, z, &memory));
            if let Err(reason) = update { calibration.refuse(reason); }
            evaluation.observe(model, self.model_epoch, now, mid, until, calibration.opened(now), || {
                Ok((memory()?, features.ok_or("missing evaluation features")?))
            });
        } else if let Some((mid, until)) = self.ahead_mid_label(now) {
            calibration.advance_labels(now, mid, until, None);
            evaluation.advance_labels(now, mid, until);
        } else {calibration.interrupt(); evaluation.interrupt();}
        if previous.as_slice() != calibration.horizons() {
            evaluation.retain_horizons(calibration.horizons());
        }
        if let Some(m)=self.market.as_mut() {
            let m=Arc::make_mut(m);
            m.calibration=calibration;
            m.evaluation=evaluation;
        }
    }

    /// `ExecutionBelief::condition` on the authoritative order and command
    /// facts (final design §5).
    /// The exchange time at which generation `generation` of order `id` took
    /// effect: that of the accepted Post that created it or amendment that
    /// requested it. Until its private order event has arrived, the
    /// generation's entry in the book as its order record states it.
    fn generation_receipt(&self, id: u64, generation: u64) -> Option<&Receipt> {
        self.order_generation_commands(id).find_map(|intent| {
            let creates = match &intent.command.action {
                Action::Post { key, .. } => key.id == id && key.generation == generation,
                Action::Amend { key, new_generation, .. } => key.id == id && *new_generation == generation,
                _ => false,
            };
            intent.receipt.as_ref().filter(|receipt| creates && receipt.outcome == ReceiptOutcome::Accepted)
        })
    }

    pub(super) fn generation_effective_ms(&self, id: u64, generation: u64) -> Option<u64> {
        self.generation_receipt(id, generation).and_then(|r| r.effective_ms.or(r.placed_ms))
    }

    /// The cold-start throughput probe (`ExecutionBelief::queue_filter_probe`):
    /// the real book and the real prints received since its last depth
    /// update with identified allocation,
    /// bounded by the caller's `states` and `stop`. Reads the state only.
    pub fn queue_filter_probe(&self, service: &crate::control::model::PublicServiceLaw, states: u64, stop: &mut dyn FnMut() -> bool) -> Result<(u64, bool)> {
        let units = *self.config.contract.units();
        let touch = self.external_touch()?;
        let mut prints = Vec::new();
        for (_, trade) in self.public_prints.trades.iter().rev()
            .take_while(|(_, trade)| trade.receive_ns > self.book.receive_ns)
        {
            let side = usize::from(trade.side > 0);
            let best = if side == 0 { touch.bid_ticks } else { touch.ask_ticks };
            if best.checked_mul(units.tick) != Some(trade.price) { continue; }
            let Some(quantity) = trade.normal_quantity.filter(|q| *q > 0 && q % units.lot == 0) else { continue };
            let lots = quantity / units.lot;
            if let Some(p) = service.public_print(side, 0, lots as u64) {
                prints.push((trade.receive_ns / 1_000_000, lots, side, p));
            }
        }
        prints.reverse();
        let odds=self.model.as_ref().and_then(|m|m.execution.queue_removal.as_ref()).map(|law|law.ahead_odds);
        crate::control::execution::ExecutionBelief::queue_filter_probe(&self.book, units.lot, &prints, odds, states, stop)
    }

    pub(super) fn refresh_execution(&mut self, public_advanced: bool) -> Result<()> {
        let units = *self.config.contract.units();
        if self.execution_inputs.as_ref().is_some_and(|inputs| {
            inputs.continuous_prints == self.execution.continuous_prints
                && inputs.depth_ms == self.execution.depth_ms
                && !self.execution.depth_rebased
                && inputs.orders.ptr_eq(&self.orders)
                && inputs.commands.ptr_eq(&self.commands)
                && inputs.book.shares_queue_depth(&self.book)
                && inputs.tick == units.tick
                && inputs.lot == units.lot
                // New BBO/mark frames can fund another chunk even if
                // the depth clock and active generations did not move.
                && !(public_advanced && self.execution.orders.values().any(|o| o.removal_pending()))
        }) {
            return Ok(());
        }
        // Both new placements see the same immutable BBO and depth clocks.
        // Resolve lazily so an unrelated event never needs a ticker.
        let mut anchors = None;
        let mut facts = Vec::with_capacity(self.active_order_ids().len());
        for (&id, managed) in self.active_orders() {
            let unacknowledged =
                matches!(managed.order.pending, Pending::Place | Pending::UnknownPlace);
            let receipt = self.generation_receipt(id, managed.generation);
            // The maximum of the two limits and totals reserves risk.
            // The old queue keeps its own limit and remaining quantity
            // until the replacement acquires its own venue evidence.
            let amend = self.pending_amend_prices(id, managed)?;
            let remaining_atoms = if amend.is_some() {
                (managed.order.total - managed.order.filled).max(0)
            } else {
                managed.order.remaining_bound()
            };
            let post_anchor = if managed.order.pending == Pending::Place
                && self.pending_commands_for_order(id).any(|(_,intent)|
                    intent.status == CommandStatus::Prepared && matches!(intent.command.action, Action::Post { .. }))
                && !self.execution.orders.contains_key(&OrderKey { id, generation: managed.generation })
            {
                let side = usize::from(managed.order.side < 0);
                let (top, evidence) = match anchors {
                    Some(pair) => pair,
                    None => {
                        let top = self.economic_bbo_at(self.clock_ns)?;
                        let pair = (top, self.depth_evidence_at(self.clock_ns, top));
                        anchors = Some(pair);
                        pair
                    }
                };
                top.filter(|t| managed.price == [t.bid, t.ask][side])
                    .and_then(|_| evidence.post_anchor(side))
            } else { None };
            facts.push(OrderFact {
                post_anchor,
                service_through_ms: self.service_through_ms[usize::from(managed.order.side < 0)],
                order_id: id,
                generation: managed.generation,
                side: managed.order.side as i8,
                price_atoms: amend.map_or(managed.price, |(_, _, previous)| previous),
                remaining_atoms,
                filled_atoms: managed.order.filled,
                resting: !unacknowledged,
                command_pending: managed.order.pending != Pending::None,
                reduce_only: managed.reduce_only,
                effective_ms: receipt.and_then(|r| r.effective_ms.or(r.placed_ms)),
                effect_confirmed: receipt.is_some_and(|r| r.effective_ms.is_some()),
                pending_amend: amend.map(|(generation, price, _)| (generation, price)),
            });
        }
        let removal_odds = self.model.as_ref().and_then(|model| model.execution.queue_removal.as_ref())
            .filter(|law| law.evidence.information.information > 0.)
            .map(|law| law.ahead_odds);
        // The installed model's admission of the FIFO expansions (none
        // before a measured one: queue laws Unknown).
        let budget = self.model.as_ref().and_then(|model| model.queue_filter_budget);
        self.execution
            .condition(facts, &self.book, units.tick, units.lot, removal_odds, budget, public_advanced)?;
        self.execution_inputs = Some(ExecutionInputs {
            continuous_prints: self.execution.continuous_prints,
            depth_ms: self.execution.depth_ms,
            commands: self.commands.clone(),
            orders: self.orders.clone(),
            book: self.book.clone(),
            tick: units.tick,
            lot: units.lot,
        });
        Ok(())
    }
    /// The model's calibrated market support (final design §14.3): a post or
    /// amend outside it is `OutOfDomain`.
    pub(super) fn check_quote_quantity(&self, action: &Action) -> Result<()> {
        let (kind, lots) = match action {
            Action::Post { lots, .. } => ("post", *lots),
            Action::Amend { total_lots, .. } => ("amend", *total_lots),
            _ => return Ok(()),
        };
        let contract = &self.config.contract;
        if lots <= 0 || lots > contract.limits.max_quantity / contract.units().lot {
            return Err(format!(
                "OutOfDomain: {kind} of {lots} lots outside the venue order quantity limit"
            ));
        }
        Ok(())
    }

    /// A candidate's two legs share one book overlay and observation time.
    pub(super) fn support_gate(&self, model: &Model, market: &MakerMarket, obligations: Option<Obligations<'_>>) -> Result<()> {
        market.freshness.as_ref().map_err(Clone::clone)?;
        // Both bounds of the own part of the book (§4.3): the market is in
        // the support only if it is whichever way the unconfirmed own
        // orders show (with a prepared plan's orders over the index).
        let (overlay, certain) = obligations.map_or((&[][..], &[][..]), |obligations| (obligations.overlay, obligations.certain));
        let (upper, lower) = self.external_touch_bounds(overlay, certain)?;
        self.check_touch_support(model, &upper, lower.as_ref()).map_err(String::from)
    }

    pub(super) fn check_touch_support(
        &self, model: &Model, upper: &Touch, lower: Option<&Touch>,
    ) -> std::result::Result<(), &'static str> {
        let support = &model.support;
        let ceiling = self.config.contract.limits.quote_spread_ceiling_ticks();
        for touch in std::iter::once(upper).chain(lower) {
            let spread = touch.spread_ticks();
            if spread <= 0 || spread > ceiling {
                return Err("OutOfDomain: spread outside the model support");
            }
            if touch.mark_floor_ticks < support.minimum_mark_ticks || touch.mark_floor_ticks > support.maximum_mark_ticks {
                return Err("OutOfDomain: mark outside the model support");
            }
        }
        Ok(())
    }
}
