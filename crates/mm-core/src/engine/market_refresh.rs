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
        let Some(model) = self.model.as_ref().filter(|_| {
            self.market.is_some() && self.model_unavailable.is_none()
        }) else {
            self.market_inputs = None;
            return Ok(());
        };
        let own = self.own_displayed_index()?;
        let gap = self.has_model_input_gap() || self.has_depth_gap();
        if self.market.as_ref().is_some_and(|m| m.degraded.is_none())
            && self.market_inputs.as_ref().is_some_and(|last| last.same(model,&self.book,own,gap))
        {
            return Ok(());
        }
        let inputs = MarketInputs {
            own_displayed: Arc::clone(&own.totals),
            certain: Arc::clone(&own.certain),
            book: self.book.clone(),
            gap,
            model: Arc::clone(model),
        };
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
    fn public_cut(&self, now: u64) -> Result<(f64, u64, &crate::facts::Ticker, super::market_evidence::DepthEvidence)> {
        self.check_model_available()?;
        let depth_until = self.current_depth_until_ns(now).ok_or("external depth expired")?;
        let ticker = self.economic_bbo_at(now)?.ok_or("public BBO expired")?;
        let ttl = self.config.safety_policy.health_ttl_ms.checked_mul(1_000_000)
            .ok_or("public health TTL overflow")?;
        let until = depth_until.min(ticker.receive_ns.saturating_add(ttl));
        if self.has_depth_gap() {
            return Err("public depth stream gap".into());
        }
        let evidence = self.depth_evidence_at(now, Some(ticker));
        if !evidence.usable() { return Err(evidence.reason().into()); }
        let own = self.own_displayed_index()?;
        let units = self.config.contract.units();
        if units.tick <= 0 || units.lot <= 0 { return Err("invalid market units".into()); }
        if !evidence.book_matches() {
            // A newer ticker identifies price if external liquidity survives
            // even maximal own display. It says nothing about deeper ranks.
            for (s, (side, price, qty)) in [(1,ticker.bid,ticker.bid_quantity),
                (-1,ticker.ask,ticker.ask_quantity)].into_iter().enumerate()
            {
                if !evidence.sweep_touch(s) { return Err(evidence.reason().into()); }
                let upper = own.totals.get(&(side,price)).copied().unwrap_or(0);
                if i128::from(qty) - upper < i128::from(units.lot) {
                    return Err("ambiguous external ticker mid".into());
                }
            }
            if ticker.bid % units.tick != 0 || ticker.ask % units.tick != 0 {
                return Err("invalid external ticker grid".into());
            }
            // Use identical tick coordinates on both ticker and L2 cuts.
            let mid = ((ticker.bid / units.tick) as f64 + (ticker.ask / units.tick) as f64) * 0.5;
            return Ok((mid, until, ticker, evidence));
        }
        let coverage = self.book.coverage.as_ref().ok_or("no public coverage")?;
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
        Ok(((pair.0 as f64+pair.1 as f64)*0.5,until,ticker,evidence))
    }

    /// An identified loss of public history. Feeds that arrive out of order
    /// and quotes past their lifetime are not one.
    fn public_stream_broken(&self) -> bool {
        self.model.is_none() || self.market.as_deref().is_none_or(|m| m.degraded.is_some())
            || !self.has_current_depth_coverage()
            || self.public_sources.get(crate::input::PublicStream::BookTicker.source())
                .is_none_or(crate::input::PublicCursor::identified_gap)
    }

    /// `public_cut` past its freshness, coverage and gap checks: what is
    /// left to refuse there is the external price behind our own display.
    fn public_stream_current(&self, now: u64) -> bool {
        let Ok(Some(ticker)) = self.economic_bbo_at(now) else { return false };
        self.current_depth_until_ns(now).is_some() && self.depth_evidence_at(now, Some(ticker)).usable()
    }

    // The baseline is defined only on exact external sizes. Never use the
    // upper or lower endpoint of an ambiguous display as a point estimate.
    fn external_microprice(&self, t: &crate::facts::Ticker, mid: f64) -> Option<f64> {
        let own = self.own_displayed_index().ok()?;
        let units = self.config.contract.units();
        let external = |side, price, quantity: i64| {
            let key = (side, price);
            let upper = own.totals.get(&key).copied().unwrap_or(0);
            if upper != own.certain.get(&key).copied().unwrap_or(0) { return None; }
            let depth = i128::from(quantity) - upper;
            (depth >= i128::from(units.lot)).then_some(depth as f64)
        };
        let bid = (t.bid / units.tick) as f64;
        let ask = (t.ask / units.tick) as f64;
        if (bid + ask) * 0.5 != mid { return None; }
        let b = external(1, t.bid, t.bid_quantity)?;
        let a = external(-1, t.ask, t.ask_quantity)?;
        Some(mid + (ask - bid) * 0.5 * ((b - a) / (b + a)))
    }

    /// Installed public coordinates at the committed cut. Do not project
    /// a leading ticker onto stale L2 or use a pending own size as depth.
    pub fn visible_market_cut(&self) -> Result<(f64, std::borrow::Cow<'_, [f64]>)> {
        let (mid, _, ticker, scope) = self.public_cut(self.clock_ns)?;
        let market = self.market.as_deref().filter(|m| m.degraded.is_none())
            .ok_or("market coordinates unavailable")?;
        let model = self.model.as_deref().ok_or("missing installed law")?;
        let z = self.cut_features(model, market, Some(ticker), scope)?
            .ok_or("unidentified visible imbalance")?;
        Ok((mid, z))
    }

    /// Current passive bid/ask consumption intensities at the committed cut.
    pub fn public_service_dynamics(&self) -> Result<crate::joint::service_moments::ServiceDynamics> {
        let (_,z)=self.visible_market_cut()?;
        let model=self.model.as_deref().filter(|_|self.model_unavailable.is_none()).ok_or("no active model")?;
        let m=self.market.as_deref().ok_or("no market")?;
        let p=&model.market.parameters;
        let h=Self::decayed_memory(model,m,self.clock_ns)?;
        use crate::joint::hawkes::EventKind;
        let idx=[p.channel_index(EventKind::ConsumeBid).ok_or("missing bid")?,
            p.channel_index(EventKind::ConsumeAsk).ok_or("missing ask")?];
        let base=p.baseline(&z)?;
        Ok(crate::joint::service_moments::ServiceDynamics {
            base:idx.map(|i|base[i]),beta:p.beta.clone(),
            initial:(0..p.beta.len()).map(|k|idx.map(|i|p.excitation[i].iter().zip(&h).map(|(a,v)|a[k]*v[k]).sum())).collect(),
            impulses:p.beta.iter().enumerate().map(|(k,b)|idx.map(|j|idx.map(|i|p.excitation[i][j][k]*b))).collect(),
        })
    }

    pub(super) fn public_mid(&self, now: u64) -> Result<(f64, u64)> {
        self.public_cut(now).map(|(mid, until, _, _)| (mid, until))
    }

    pub fn public_fair_at(&self, now:u64) -> Result<crate::control::fair::Fair> {
        let model=self.model.as_deref().filter(|_|self.model_unavailable.is_none()).ok_or("market model unavailable")?;
        let (mid,_,ticker,scope)=self.public_cut(now)?;
        let m=self.market.as_deref().filter(|m|m.degraded.is_none()).ok_or("market degraded")?;
        let memory=Self::decayed_memory(model,m,now)?;
        crate::control::fair::Projection::new(model).projection(mid,&memory,self.cut_features(model,m,Some(ticker),scope)?.as_deref().ok_or("missing market features")?,
            &m.calibration,None,u64::MAX).map(|(fair,_)|fair)
    }

    /// Run after transport health advances, even on trades without an L2 change.
    pub(super) fn observe_public_fair(&mut self) -> Option<(f64,u64)> {
        let _span=crate::joint::timing::FAIR.start();
        let now=self.clock_ns;
        let Some(m) = self.market.as_mut() else { return self.public_mid(now).ok() };
        let market = Arc::make_mut(m);
        let mut evaluation = std::mem::take(&mut market.evaluation);
        let mut calibration = std::mem::take(&mut market.calibration);
        let cut = self.public_cut(now).ok();
        let quality = cut.as_ref().map(|v| (v.0,v.1));
        if let (Some(model), Some(m)) = (self.model.as_deref(), self.market.as_deref())
            && m.degraded.is_none()
            && let Some((mid, until, ticker, scope)) = cut
        {
            // The two consumers share this exact cut. Neither forces a
            // decay on events where both have only outstanding windows.
            let decayed = std::cell::OnceCell::new();
            let memory = || decayed.get_or_init(|| Self::decayed_memory(model, m, now))
                .as_deref().map_err(Clone::clone);
            let observed = self.cut_features(model, m, Some(ticker), scope);
            let features = observed.as_ref().ok().and_then(|v| v.as_deref());
            calibration.observe_clock(model, now, mid, until);
            calibration.advance_labels(now, mid, until, features.and_then(|z| z.get(1)).copied());
            let update = match features {
                Some(z) => calibration.observe(model, now, mid, until, || self.external_microprice(ticker, mid), z, &memory),
                None => {
                    calibration.observe_masked(now, mid, until);
                    Err(observed.as_ref().err().cloned().unwrap_or_else(|| "missing market features".into()))
                }
            };
            let live = match update {
                Ok(live) => live,
                Err(reason) => { calibration.refuse(reason); None }
            };
            evaluation.observe(model, self.model_epoch, now, mid, until, live, || {
                Ok((memory()?, features.ok_or("missing evaluation features")?))
            });
        } else {
            // Our own display can hide the external price of an unbroken stream.
            if self.public_stream_broken() { calibration.interrupt(); }
            else if self.public_stream_current(now) { calibration.censor(); }
            else { calibration.hold(); }
            evaluation.interrupt();
        }
        // A retired horizon may have had an open window when the grid
        // changed. Drop it once that window matures, even on a stable grid.
        evaluation.retain_horizons(calibration.horizons());
        if let Some(m)=self.market.as_mut() {
            let m=Arc::make_mut(m);
            m.calibration=calibration;
            m.evaluation=evaluation;
        }
        quality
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

    pub fn generation_effective_ms(&self, id: u64, generation: u64) -> Option<u64> {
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
            inputs.prepared_ticker.is_none_or(|seq| seq == self.public_sources
                .get(crate::input::PublicStream::BookTicker.source()).and_then(|c| c.native_sequence))
                && inputs.continuous_prints == self.execution.continuous_prints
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
            let unsent_post = managed.order.pending == Pending::Place
                && self.pending_commands_for_order(id).any(|(_,intent)|
                    intent.status == CommandStatus::Prepared && intent.attempted_ns.is_none()
                        && matches!(intent.command.action, Action::Post { .. }));
            let post_anchor = if unsent_post {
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
                unsent_post, post_anchor,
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
        let prepared_ticker = anchors.map(|_| self.public_sources
            .get(crate::input::PublicStream::BookTicker.source()).and_then(|c| c.native_sequence));
        self.execution
            .condition(facts, &self.book, units.tick, units.lot, removal_odds, budget, public_advanced)?;
        self.execution_inputs = Some(ExecutionInputs {
            prepared_ticker,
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

    pub(super) fn support_gate(&self, model: &Model, market: &MakerMarket) -> Result<()> {
        market.freshness.as_ref().map_err(Clone::clone)?;
        let (_, scope) = market.touch.as_ref().map_err(Clone::clone)?;
        let (upper, lower) = self.pricing_touch(*scope)?;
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
