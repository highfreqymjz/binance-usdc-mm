use super::*;

impl State {
    fn catch_up(&self, market: &mut MarketState, model: &Model, cut: Option<u64>, now: u64) -> Result<()> {
        let cut = cut.ok_or("missing initialization cut")?;
        let replay = &self.public_prints.replay.events;
        let (mut start, mut end) = (0, replay.len());
        while start < end {
            let mid = start + (end - start) / 2;
            if replay[mid].0 < cut { start = mid + 1; } else { end = mid; }
        }
        for index in start..replay.len() {
            let event = &replay[index].1;
            let at = match event { Excitation::Trade(t, _) => t.receive_ns, Excitation::Depth(t, _) => *t };
            if at > now || model.model_time(at)? < market.memory.time {
                return Err("nonchronological market suffix".into());
            }
            match event {
                Excitation::Trade(t, d) => market.observe_trade(&model.market, t, self.config.contract.units().lot, *d)?,
                Excitation::Depth(t, marks) => market.observe_depth_marks(&model.market, *t, marks)?,
            }
        }
        market.advance(&model.market, now)
    }


    pub(super) fn apply_model_install(
        &mut self,
        model: &Arc<Model>,
        now_ns: u64,
        memory_cut: Option<u64>,
        cuts_verified: bool,
    ) -> Result<()> {
        self.clock(now_ns)?;
        model.validate()?;
        self.check_model_contract(model)?;
        // A release can spend time in flight after its authenticated
        // learner cut. A new trade gap invalidates that handoff.
        if self.has_model_input_gap() {
            return Err("market installation requires continuous aggregate trade history".into());
        }
        // A planned basis replacement is a single authenticated WAL
        // transition. No retirement is visible if reconstruction,
        // trade-head validation, settlement or chain verification fails.
        let replacing = self.model.is_some();
        if let Some(previous) = self.model.as_deref() {
            self.check_model_retirement(now_ns)?;
            if !cuts_verified || !self.model_cuts_verified()
                || !self.session_settled() || self.ledger.missing_fees() != 0
                || self.maker_write_in_flight() || self.model_unavailable.is_some()
                || self.market.as_ref().is_none_or(|m| m.degraded.is_some())
                || self.carried_memory.is_some()
                || model.market.shares_memory_basis(&previous.market)
                || !model.covers_model_evidence(previous)
                || (previous.market.qualification.is_some() && model.market.qualification.is_none())
            {
                return Err("market basis replacement requires a healthy settled epoch and current evidence".into());
            }
            let stays = &model.market.conditional_exposure;
            if !stays.complete || stays.points.is_empty() || stays.covered_seconds <= 0. {
                return Err("market basis replacement lacks covered conditional exposure".into());
            }
            let bound = model.market.prehistory_cut.as_ref()
                .ok_or("market basis replacement lacks reconstruction evidence")?;
            if bound.assumption_parameters_sha256 != model.market.parameters_sha256
                || !bound.through.covers(model.market.evidence_cut())
                || bound.formed_from_ns > now_ns
                || model.market.memory_initialization.as_ref().is_some_and(|m| m.through != bound.through)
                || !memory_cut.is_some_and(|cut| self.public_prints.covers_since(cut))
            {
                return Err("market basis replacement requires a covered initialization cut".into());
            }
        }
        if self.model_fault.is_some() {
            return Err("model installation while a model fault is latched".into());
        }
        if let Some(expected) = &self.replacement_market
            && !expected.covers(&model.market)?
        {
            return Err("model installation does not match the recorded replacement market".into());
        }
        // A strictly newer fit may supersede the retired target only
        // with a fresh reconstruction and a continuous replay suffix.
        if let Some(expected) = &self.replacement_market
            && expected.changes_basis(&model.market)?
            && !(model.market.prehistory_cut.as_ref().is_some_and(|bound|
                bound.formed_from_ns <= now_ns && bound.through.covers(&model.market.trained_through))
                && memory_cut.is_some_and(|cut| self.public_prints.covers_since(cut)))
        {
            return Err("market memory reconstruction does not match the installation cut".into());
        }
        if memory_cut.is_some_and(|cut| cut > self.sequence) {
            return Err("model installation cut is ahead of the Core state".into());
        }
        let model: Arc<Model> = Arc::clone(model);
        let mut market = MarketState::new(&model, model.sha256()?, now_ns)?;
        let mut formed_ns = now_ns;
        if let Some(carried) = self.carried_memory.take()
            && carried.matches(&model.market)
            && carried.at_ns == now_ns
            && carried.last_trade_receive_ns == self.last_public_trade.as_ref().map(|trade| trade.receive_ns)
        {
            // Reuse only at the same cut. There is no filter for trades
            // between retirement and a later installation.
            let time = model.model_time(carried.at_ns)?;
            market.memory = crate::joint::hawkes::Memory::from_state(
                &model.market.parameters,
                time,
                carried.h,
            )?.into();
            market.trades = carried.trades;
            market.last_trade_receive_ns = carried.last_trade_receive_ns;
            market.omitted_prehistory_from_ns = carried.omitted_prehistory_from_ns;
            formed_ns = carried.formed_ns.min(now_ns);
        } else if let Some(initial) = model.market.memory_initialization.as_ref() {
            let memory_trade_origin_ns = initial
                .last_recovery_ns
                .unwrap_or(model.market.time_origin_ns)
                .max(model.market.time_origin_ns);
            let mismatch = "market memory reconstruction does not match the installation cut";
            if !memory_cut.is_some_and(|cut| self.public_prints.covers_since(cut)) {
                return Err(mismatch.into());
            }
            let prior = self.public_prints.replay.prior(memory_cut.ok_or(mismatch)?);
            if initial.last_trade_receive_ns != prior.filter(|at| *at >= memory_trade_origin_ns)
                || initial.formed_ns > now_ns
            {
                return Err(mismatch.into());
            }
            market.memory = crate::joint::hawkes::Memory::from_state(
                &model.market.parameters,
                model.model_time(initial.formed_ns)?,
                initial.memory_h.clone(),
            )?.into();
            market.trades = initial.trades;
            market.last_trade_receive_ns = initial.last_trade_receive_ns;
            self.catch_up(&mut market, &model, memory_cut, now_ns)?;
            formed_ns = model.market.prehistory_cut.as_ref()
                .filter(|bound| bound.formed_from_ns <= initial.formed_ns)
                .map_or(initial.formed_ns, |bound| bound.formed_from_ns);
            // The reconstruction is exact from its first retained
            // trade; history before the cut starts at its mean.
            market.omitted_prehistory_from_ns = model.market.prehistory_cut.as_ref()
                .map(|cut| cut.formed_from_ns.min(initial.formed_ns));
        } else if let Some(bound) = model.market.prehistory_cut.as_ref()
            && bound.formed_from_ns <= now_ns
        {
            if !memory_cut.is_some_and(|cut| self.public_prints.covers_since(cut))
                || memory_cut.and_then(|cut| self.public_prints.replay.prior(cut)).is_some()
            {
                return Err("live market memory required for observed trades".into());
            }
            market.memory = crate::joint::hawkes::Memory::empty(
                &model.market.parameters,
                model.model_time(bound.formed_from_ns)?,
            )?.into();
            self.catch_up(&mut market, &model, memory_cut, now_ns)?;
            formed_ns = bound.formed_from_ns;
            market.omitted_prehistory_from_ns = Some(bound.formed_from_ns);
        }
        if let Some(previous)=self.market.as_deref().filter(|m| m.degraded.is_none())
            && !self.has_model_input_gap() && !self.has_depth_gap()
            && let Some(old)=self.model.as_ref()
            && old.market_basis_sha256()? == model.market_basis_sha256()? {
            market.calibration=previous.calibration.clone();
            market.evaluation=previous.evaluation.clone();
        } else if let Some(previous) = self.market.as_deref() {
            market.calibration.carry_measurements(&previous.calibration);
        }
        if replacing {
            model.market.prehistory_cut_at(Some(formed_ns), now_ns)?;
            // MarketState::new starts degraded until the first book.
            // Form features and the stationary prefix on the new
            // basis before replacing the currently usable memory.
            if self.book.invalid.is_some() || self.has_depth_gap() {
                return Err("replacement requires continuous book and trade coverage".into());
            }
            let own = self.own_displayed_index()?;
            market.observe_book(&model.market, &self.book, &own.totals, &own.certain)?;
            if market.degraded.is_some() {
                return Err("replacement memory lacks initialized market coordinates".into());
            }
            self.market_inputs = None;
        }
        self.model_epoch = self
            .model_epoch
            .checked_add(1)
            .ok_or("model epoch overflow")?;
        self.model = Some(model);
        self.model_cuts_verified = cuts_verified;
        self.market = Some(Arc::new(market));
        self.clear_control();
        self.model_since_ns = Some(formed_ns);
        self.model_unavailable = None;
        self.replacement_market = None;
        Ok(())
    }
}
