use super::*;

impl State {
    pub(super) fn waiting_quote_gate(&self, action: &Action, now_ns: u64) -> Result<()> {
        if !matches!(action, Action::Post { .. } | Action::Amend { .. }) {
            return Ok(());
        }
        self.check_model_available()?;
        self.authority_rate_gate(now_ns)?;
        let model = self.model.as_deref().ok_or("OutOfDomain: no model declares a support")?;
        let market = self.maker_market(now_ns);
        self.support_gate(model, &market)?;
        // Waiting commands already appear in execution_obligations.
        let pending = self.execution_obligations()?;
        self.quote_gate(action, &market, Obligations::of(&pending))
    }

    /// Waiting and dispatch both bind the entire funded remainder.
    pub(super) fn quote_gate(
        &self, action: &Action, market: &MakerMarket,
        obligations: Obligations<'_>,
    ) -> Result<()> {
        self.check_quote_quantity(action)?;
        // Standalone admission checked support above. Dispatch checked it
        // on the reconstructed pre-wire view, with the real account intact.
        market.freshness.as_ref().map_err(Clone::clone)?;
        let (side, ticks) = match action {
            Action::Post { key, side, price, lots } => {
                let (p, n) = self.units(*price, *lots)?;
                if self.config.contract.limits.below_notional(p, n) {
                    self.check_passive_close(key.id, *side, p, n, obligations)?;
                }
                (i64::from(*side), *price)
            }
            Action::Amend { key, price, .. } => {
                let order = self.orders.get(&key.id).ok_or("unknown amend order")?;
                (order.order.side, *price)
            }
            Action::Cancel { .. } | Action::Reduce { .. } => return Ok(()),
        };
        let price = ticks.checked_mul(self.config.contract.units().tick).ok_or("quote price overflow")?;
        self.check_quote_leg((side, price), market, obligations)
    }

    fn check_quote_leg(
        &self, (side, price): (i64, i64),
        market: &MakerMarket, obligations: Obligations<'_>,
    ) -> Result<()> {
        if !self.config.mandate.allows_side(side) {
            return Err("risk mandate does not authorize quoting this side".into());
        }
        // Validate the historical observation's units without assuming
        // that its size is still available at the current price.
        if crate::control::execution::covered_depth_lots(
            &self.book, i8::try_from(side).map_err(|_| "invalid order side")?,
            price, self.config.contract.units().lot,
        ).is_none() {
            return Err("Unknown: invalid covered depth level".into());
        }
        Self::passive_quote_eligibility_from(side, price, market, obligations)?;
        Self::price_band_gate(side, price, market)
    }
    pub(super) fn current_rate_authority(&self, now_ns: u64) -> Result<&crate::input::AuthorityObservation> {
        let observed = self
            .authority_sources
            .get("/fapi/v1/exchangeInfo")
            .ok_or("official request limits unavailable")?;
        if observed.receive_ns > now_ns
            || observed.valid_until_ns.is_none_or(|until| now_ns >= until)
            || observed.rate_limits.is_empty()
            || observed.contract_sha256
                != self.contract_identity()?
        {
            return Err("official request limits stale or unidentified".into());
        }
        Ok(observed)
    }

    /// Exchange capacities are upper bounds on the configured local budget.
    /// Refresh cannot grant a larger mandate or silently remove a dimension.
    pub(crate) fn authority_rate_gate(&self, now_ns: u64) -> Result<()> {
        let reduce = self.config.contract.capabilities.reduce_only_limit
            || self.config.contract.capabilities.reduce_only_market;
        let kinds = [
            "cancel",
            "query",
            "deadman",
            "cancel_all_orders",
            "public_read",
            "listen_key",
            "ws_connect",
            "ws_message",
        ].into_iter().chain(reduce.then_some("reduce"));
        let needed = |key: &String| {
            key.starts_with("x-mbx-used-weight-")
                || kinds.clone().any(|kind| {
                    self.requests
                        .command_costs
                        .get(kind)
                        .and_then(|costs| costs.get(key))
                        .is_some_and(|cost| *cost > 0)
                })
                || self
                    .config
                    .requests
                    .budget
                    .protected
                    .get(key)
                    .is_some_and(|cost| *cost > 0)
        };
        if self.requests.budget.protected.is_empty()
            || self.requests.budget.limits.keys().any(|key| {
                needed(key)
                    && self
                        .requests
                        .budget
                        .protected
                        .get(key)
                        .copied()
                        .unwrap_or(0)
                        == 0
            })
        {
            return Err("derived protection request reserve unavailable".into());
        }
        let observed = self.current_rate_authority(now_ns)?;
        if !observed
            .rate_limits
            .keys()
            .any(|key| key.starts_with("x-mbx-used-weight-"))
        {
            return Err("official REQUEST_WEIGHT unavailable".into());
        }
        for (key, live) in &observed.rate_limits {
            let local = self
                .requests
                .budget
                .limits
                .get(key)
                .ok_or("official request dimension missing from local budget")?;
            if live.window_ms == 0
                || live.capacity == 0
                || local.window_ms != live.window_ms
                || local.capacity > live.capacity
            {
                return Err("local request budget exceeds official limits".into());
            }
        }
        if self
            .requests
            .budget
            .limits
            .keys()
            .any(|key| key.starts_with("x-mbx-") && !observed.rate_limits.contains_key(key))
        {
            return Err("configured request dimension absent from official response".into());
        }
        Ok(())
    }
    fn price_band_gate(side: i64, price_atoms: i64, market: &MakerMarket) -> Result<()> {
        let Some(bounds) = &market.band else { return Ok(()) };
        let &[minimum_ask, maximum_bid] = bounds.as_ref().map_err(Clone::clone)?;
        let price = i128::from(price_atoms);
        if side == 0 || price <= 0 {
            return Err("invalid price band check".into());
        }
        if (side > 0 && price > maximum_bid) || (side < 0 && price < minimum_ask) {
            return Err("quote outside the venue price band around the official mark".into());
        }
        Ok(())
    }

    /// The venue band (Binance `PERCENT_PRICE`) around the current Official
    /// Mark (`State::current_official_mark`). No fixed Mark age and no
    /// margin: a quote inside the band at the latest Mark that the venue's
    /// own Mark has moved past by the time it arrives is refused (-4016,
    /// -4024, a definite "not placed"), a real outcome of the conditional
    /// command law whose cost V carries, not a loss to guard here.
    pub(super) fn maker_market(&self, now_ns: u64) -> MakerMarket {
        let mark = self.live_mark(now_ns);
        let freshness = if self.current_depth_until_ns(now_ns).is_none() {
            Err("OutOfDomain: canonical depth outside transport freshness or coverage".into())
        } else if mark.is_none() {
            Err("OutOfDomain: canonical Mark outside source or receive freshness".into())
        } else {
            Ok(())
        };
        let touch = self.economic_bbo_at(now_ns).and_then(|top| {
            let t = top.ok_or("Unknown: missing current Maker BBO")?;
            Ok(([t.bid, t.ask], self.depth_evidence_at(now_ns, top)))
        });
        let band = self.config.contract.price_band.as_ref().map(|band| {
            let (mark, _) = mark.ok_or("Unknown: no current official mark for the price band: new quotes withheld")?;
            band.quote_bounds(mark)
        });
        MakerMarket { freshness, touch, band }
    }

    /// The Official Mark as a current authoritative fact: the latest
    /// receipt of the Mark stream on its current run, which has no
    /// identified gap. No fixed age: the venue publishes it on its own
    /// period, a silent connection is the transport and account health's
    /// to judge (`safety_policy`), and its validity at a decision is
    /// `current_mark_until_ns`. A Mark taken from account
    /// evidence before any stream receipt is not current.
    pub fn current_official_mark(&self) -> Option<&crate::facts::OfficialMark> {
        self.mark_source().map(|(mark, _)| mark)
    }

    pub(super) fn mark_source(&self) -> Option<(&crate::facts::OfficialMark, &crate::input::PublicCursor)> {
        let mark = self.official_mark.as_ref()?;
        let cursor = self.public_sources.get(crate::input::PublicStream::Mark.source())?;
        (!cursor.identified_gap() && cursor.last_receive_ns == mark.receive_ns).then_some((mark, cursor))
    }

    fn passive_quote_eligibility_from(
        side: i64,
        price: i64,
        market: &MakerMarket,
        obligations: Obligations<'_>,
    ) -> Result<()> {
        if obligations.iter().any(|(_, order)| order.side != side
            && order.prices.iter().any(|own| if side > 0 { price >= own } else { price <= own }))
        { return Err("quote crosses a reachable opposite own order".into()); }
        // support_gate already proved book validity and freshness.
        let &([bid, ask], scope) = market.touch.as_ref().map_err(Clone::clone)?;
        if !scope.permits(usize::from(side < 0), price, [bid, ask]) {
            return Err(format!("Unknown: Maker price outside passive support ({})", scope.reason()).into());
        }
        Ok(())
    }

    pub(super) fn current_book_ticker(&self, now_ns: u64) -> Result<Option<&crate::facts::Ticker>> {
        let source = crate::input::PublicStream::BookTicker.source();
        let ttl_ns = self
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("public health TTL overflow")?;
        Ok(self.last_ticker.as_ref().filter(|ticker| {
            now_ns.checked_sub(ticker.receive_ns).is_some_and(|age| age < ttl_ns)
                && self.public_sources.get(source).is_some_and(|cursor| {
                    !cursor.identified_gap() && cursor.last_receive_ns == ticker.receive_ns
                })
        }))
    }
    /// The committed native, two-sided BBO from the current source run.
    pub fn economic_bbo_at(&self, at_ns: u64) -> Result<Option<&crate::facts::Ticker>> {
        Ok(self.current_book_ticker(at_ns)?.filter(|ticker| {
            ticker.bid > 0 && ticker.ask > ticker.bid
                && ticker.bid_quantity > 0 && ticker.ask_quantity > 0
                && !self.public_sources.get(crate::input::PublicStream::DepthDelta.source()).is_some_and(|depth| {
                    // Do not resurrect an older or contradictory quote on
                    // late delivery. Broken L2 cannot veto independent BBO.
                    self.has_current_depth_coverage()
                        && self.public_sources.get(crate::input::PublicStream::BookTicker.source()).is_some_and(|top| {
                            depth.epoch > top.epoch || (depth.epoch == top.epoch
                                && top.native_sequence.is_some_and(|id| id <= self.book.sequence)
                                && self.matching_sides(ticker) != [true; 2])
                        })
                })
        }))
    }

    /// Working Makers at or through the observed opposite price that have
    /// no command in flight (`Engine::prepare_crossed_cancels`).
    pub fn crossed_orders(&self, now_ns: u64) -> Result<Vec<OrderKey>> {
        let mut crossed = Vec::new();
        if !self.config.contract.capabilities.cancel || self.active_orders().len() == 0 {
            return Ok(crossed);
        }
        let Some(top) = self.economic_bbo_at(now_ns)? else { return Ok(crossed) };
        let top_ms = self.public_sources.get(crate::input::PublicStream::BookTicker.source())
            .and_then(|cursor| cursor.last.as_ref()?.transaction_ms);
        for (&id, managed) in self.active_orders() {
            let order = &managed.order;
            if managed.reduce_only || order.pending != Pending::None || order.remaining_bound() <= 0 {
                continue;
            }
            if (order.side > 0 && managed.price >= top.ask) || (order.side < 0 && managed.price <= top.bid) {
                // A late acknowledgement may refer to a generation that
                // did not exist at this quote. Equal ms gives no ordering.
                if self.generation_effective_ms(id, managed.generation)
                    .is_some_and(|effect| top_ms.is_none_or(|ms| ms <= effect))
                {
                    continue;
                }
                let key = OrderKey { id, generation: managed.generation };
                if !self.reported_full(&key, order.total) { crossed.push(key); }
            }
        }
        Ok(crossed)
    }

    /// Activate after `activate_ready` has checked current quote gates.
    /// Any joint plan of the Core's legal domain: at most one ordinary
    /// command per side (Post, Cancel or Amend, in any combination with the
    /// other side's, or Keep there). A reduction is protective, never an
    /// economic quote. Checked at commit and in the live decision's legal
    /// domain (`check_live_plan`).
    pub(super) fn check_economic_sides(&self, plan: &Plan) -> Result<()> {
        let mut sides = [false; 2];
        for command in &plan.commands {
            let side = match &command.action {
                Action::Post { side, .. } => i64::from(*side),
                Action::Cancel { key } | Action::Amend { key, .. } => self.orders.get(&key.id)
                    .ok_or("economic command targets an unknown order")?.order.side,
                Action::Reduce { .. } => {
                    return Err("economic quote plan has a protective reduction".into());
                }
            };
            Self::claim_economic_side(&mut sides, side)?;
        }
        Ok(())
    }

    fn claim_economic_side(sides: &mut [bool; 2], side: i64) -> Result<()> {
        let slot = match side {
            1 => 0,
            -1 => 1,
            _ => return Err("economic command has an invalid side".into()),
        };
        if std::mem::replace(&mut sides[slot], true) {
            return Err("economic quote plan has more than one command on a side".into());
        }
        Ok(())
    }

    /// The live decision's legal domain for `plan` (final design §6.1):
    /// prepared at `now` until `expires_ns`, every command activates at
    /// once (`Prepared`), and the plan passes what the Core checks before
    /// it sends (`check_maker_send`): each Post/Amend's quote gate
    /// (under the cut's model) and the risk gate
    /// (margin, the authorized stress loss) on the state the
    /// whole prepared plan leaves. Read without copying the state: the
    /// account's obligations at the cut (`base`, built once per decision)
    /// with each prepared order's obligation over them (`overlay`, a buffer
    /// reused by every candidate) and the cut's risk base (`risk`,
    /// `State::risk_cut`). Allocates nothing for a legal plan. Its work is
    /// charged to the search (`work`): one unit per obligation read, per
    /// Post/Amend checked; exhaustion ends the search, never a refusal.
    ///
    /// Preparing a plan inserts all its commands before activating any, so
    /// the activation of each already reads every plan command's
    /// obligation (`execution_obligations` counts the pending ones at the
    /// same prices and sizes as their activated orders): the risk gate of
    /// the last maker activation, on the whole plan, is the strictest and
    /// is the one checked here. A command waiting on another's
    /// acknowledgement is not prepared at once and is refused. Commands
    /// already waiting in the Core are left as they are. This rests on one
    /// premise of the Core's activation gates: with the facts unchanged,
    /// each of them (account and feed freshness, the quote gate's
    /// freshness, the request windows) can only
    /// lapse as time passes, never come to hold; so no waiting command
    /// activates at this cut that did not at the Core's last event. A gate
    /// that time could open would break the equivalence with preparing.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn check_live_plan(
        &self, plan: &Plan, now: u64, expires_ns: u64, model: &Model,
        base: &BTreeMap<u64, OwnDisplay>, risk: &Result<RiskCut>, market: &MakerMarket,
        overlay: &mut Vec<(u64, OwnDisplay)>,
        review: Option<&crate::control::inventory::ResourceLimitedWork>,
    ) -> Result<()> {
        if plan.commands.is_empty() {
            return Err("live plan has no executable command".into());
        }
        if let Some(work) = review { work.check_deadline()?; }
        let makers = self.validate_plan_prefix(plan, now, expires_ns)?;
        overlay.clear();
        let mut active = self.active_orders().len();
        // Missing venue evidence must not look like a zero order limit.
        // A pure cancellation remains independent of maker evidence.
        let risk = if makers > 0 {
            if self.config.mandate.operating.is_none() {
                return Err("ordinary risk requires operating authorization".into());
            }
            Some(risk.as_ref().map_err(Clone::clone)?)
        } else {
            None
        };
        let mut sides = [false; 2];
        let mut quotes = [None; 2];
        for (index, command) in plan.commands.iter().enumerate() {
            let (id, post) = match &command.action {
                Action::Post { key, .. } => (key.id, Some(key)),
                Action::Amend { key, .. } | Action::Cancel { key } => (key.id, None),
                Action::Reduce { .. } => return Err("economic quote plan has a protective reduction".into()),
            };
            let (order, amend) = self.activation(command, now, active)?;
            // A third action must duplicate a side and fails before indexing.
            Self::claim_economic_side(&mut sides, order.order.side)?;
            if matches!(command.action, Action::Cancel { .. }) {
                // An unsent cancellation changes neither display nor liability.
                continue;
            }
            active += usize::from(post.is_some());
            // Activation checked the exchange grid and quantity. The reserved
            // order price can exceed the actual target of a downward amend.
            let price = amend.map_or(order.price, |(new, _)| new);
            quotes[index] = Some((order.order.side, price));
            let display = Self::display_of(&order, amend)?.ok_or("an activated order holds no obligation")?;
            overlay.push((id, display));
        }
        let Some(risk) = risk else { return Ok(()) };
        let obligations = Obligations { base, overlay, retired: None };
        if let Some(work) = review { work.check_deadline()?; }
        self.support_gate(model, market)?;
        for quote in quotes.into_iter().flatten() {
            self.check_quote_leg(quote, market, obligations)?;
        }
        self.check_risk_at(risk, now, obligations, active).map(|_| ())
    }
}
