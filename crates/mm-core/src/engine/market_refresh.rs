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
            if self.market_inputs.take().is_some() || self.surface.current_ns() != 0 {
                self.surface.interrupt("model");
            }
            return Ok(());
        };
        self.surface.bind_market(&model.market)?;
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
        // Never start a window on a cached book after a model change, gap
        // or private event. Its timestamp would precede its own features.
        let fresh = self.market_inputs.as_ref().is_some_and(|last| {
            last.book.epoch != inputs.book.epoch || last.book.sequence != inputs.book.sequence
        });
        let ambiguous = inputs.own_displayed != inputs.certain;
        if market.degraded.is_some() {
            self.surface.interrupt(if inputs.book.invalid.is_some() { "book" }
                else if inputs.gap { "gap" } else { "features" });
        } else if !fresh && self.market_inputs.as_ref().is_some_and(|last|
            last.own_displayed != inputs.own_displayed || last.certain != inputs.certain
        ) {
            // Reusing the cached external ladder would keep a cancelled own
            // quantity subtracted or let a fresh own order serve itself.
            self.surface.private_transition(self.clock_ns);
        } else if fresh && inputs.book.receive_ns > self.surface.current_ns() {
            use crate::control::decide::{external_book, origin_clocks};
            let observation = external_book(
                &inputs.book, inputs.book.receive_ns,
                self.control.as_ref().map(|c| i64::from(c.continuation.maximum_gross_lots)),
                &inputs.own_displayed,
            );
            if let Ok(mut b) = observation {
                // Both external depth bounds must agree on the touch price.
                // Uncertain sizes cannot establish a rank. The guaranteed
                // external ladder bounds any terminal sweep from below in size.
                if ambiguous && !external_book(&inputs.book,inputs.book.receive_ns,None,&inputs.certain)
                    .is_ok_and(|upper| upper.price == b.price)
                {
                    self.surface.interrupt("ambiguous");
                    self.market_inputs = Some(inputs);
                    return Ok(());
                }
                let origin = (|| {
                    if ambiguous { return None; }
                    let now = self.clock_ns;
                    let market = self.market.as_deref()?;
                    let memory = Self::decayed_memory(&inputs.model, market, now).ok()?;
                    let clocks = origin_clocks(&mut b, &inputs.model, &memory, market.features.as_deref()?,
                        &self.config.contract, self.ledger.position / inputs.book.units.lot,
                        self.execution.orders.values()).ok()?;
                    Some((clocks, memory))
                })();
                let (clocks, memory) = origin.unzip();
                self.surface.observe_clocks(b, clocks, memory.unwrap_or_default(), &inputs.model.market,
                    self.ledger.position / inputs.book.units.lot, |side, tick| {
                    let book = &inputs.book;
                    let coverage = book.coverage.as_ref()?;
                    let price = tick.checked_mul(book.units.tick)?;
                    if price < coverage.bid_floor || price > coverage.ask_ceiling { return None; }
                    let (levels, direction) = if side == 0 { (&book.bids, 1) } else { (&book.asks, -1) };
                    let own = inputs.own_displayed.get(&(direction, price)).copied().unwrap_or(0);
                    if ambiguous && inputs.certain.get(&(direction,price)).copied().unwrap_or(0) != own {
                        return None;
                    }
                    let external = i128::from(levels.get(&price).copied().unwrap_or(0)) - own;
                    let lot = i128::from(book.units.lot);
                    if external < 0 || lot <= 0 || external % lot != 0 { return None; }
                    i64::try_from(external / lot).ok()
                });
                if ambiguous { self.surface.private_transition(self.clock_ns); }
            } else {
                self.surface.interrupt("ladder");
            }
        } else if fresh {
            // A second update at the same timestamp cannot reuse old depth.
            self.surface.interrupt("clock");
        }
        self.market_inputs = Some(inputs);
        Ok(())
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
    /// update (the most recent print alone when none), at `allocation`,
    /// bounded by the caller's `states` and `stop`. Reads the state only.
    pub fn queue_filter_probe(&self, allocation: f64, states: u64, stop: &mut dyn FnMut() -> bool) -> Result<(u64, bool)> {
        let units = *self.config.contract.units();
        let print = |trade: &crate::facts::PublicTrade| {
            let lots = trade.normal_quantity.map_or(0, |quantity| quantity / units.lot);
            (trade.receive_ns / 1_000_000, lots, usize::from(trade.side > 0))
        };
        let mut prints: Vec<(u64, i64, usize)> = self.public_trade_bridge.trades.iter().rev()
            .take_while(|(_, trade)| trade.receive_ns > self.book.receive_ns)
            .map(|(_, trade)| print(trade)).collect();
        prints.reverse();
        if prints.is_empty()
            && let Some(trade) = &self.last_public_trade
        {
            prints.push(print(trade));
        }
        crate::control::execution::ExecutionBelief::queue_filter_probe(&self.book, units.lot, &prints, allocation, states, stop)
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
        // The privately calibrated odds of the removal allocation; the
        // uniform base allocation without a released law (final design §6).
        let removal_odds = self.model.as_ref().and_then(|model| model.execution.queue_removal.as_ref())
            .map_or(1.0, |law| law.ahead_odds);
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
