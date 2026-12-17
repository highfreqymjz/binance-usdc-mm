use super::*;

impl State {
    pub(super) fn control_inputs_for_model(
        &self,
        model: &Model,
        market: &MarketState,
        now_ns: u64,
        account: &ControlAccountCut,
        checked_memory: Option<Vec<Vec<f64>>>,
    ) -> Result<(ControlInputs<'_>, u64)> {
        let lattice = self.funded_inventory_lattice(account)?;
        self.control_inputs_at_lattice(model, market, now_ns, (account, &lattice), checked_memory)
    }

    pub(super) fn control_inputs_at_lattice(
        &self,
        model: &Model,
        market: &MarketState,
        now_ns: u64,
        (account, lattice): (&ControlAccountCut, &std::ops::RangeInclusive<i64>),
        checked_memory: Option<Vec<Vec<f64>>>,
    ) -> Result<(ControlInputs<'_>, u64)> {
        if let Some(reason) = market.degraded.as_ref().or(self.model_unavailable.as_ref()) {
            return Err(format!("Unknown: market coordinates unavailable: {reason}"));
        }
        if now_ns < self.clock_ns {
            return Err("decision clock regression".into());
        }
        let contract = &self.config.contract;
        let units = contract.units();
        units.validate()?;
        let depth_until = self.current_depth_until_ns(now_ns)
            .ok_or("Unknown: canonical depth outside current coverage or transport freshness")?;
        let (mark, mark_until) = self.live_mark(now_ns)
            .ok_or("Unknown: canonical Mark outside source or receive freshness")?;
        let (touch, lower) = self.external_touch_bounds(&[], &[])?;
        self.check_touch_support(model, &touch, lower.as_ref())
            .map_err(|_| "market outside the model support")?;
        // A background cut and the Trader may have different excitations
        // at the same nanosecond. Read only this cut's immutable memory.
        let memory_h = match checked_memory {
            Some(h) => h,
            None => Self::decayed_memory(model, market, now_ns)?,
        };
        let inventory_lots = self.ledger.position / units.lot;
        let money_scale = 10_f64.powi(i32::from(contract.money_decimals));
        let money_per_lot_tick = contract.notional(units.tick, units.lot)? as f64 / money_scale;
        // Capacity before checking each candidate's price and minimum notional.
        let (low, high) = account.reachable;
        // funded_inventory_lattice proved mandate completeness, positive
        // lot size and alignment. Keep the path back to flat on either side.
        if low > high || lattice.is_empty() {
            return Err("invalid authorized quote-domain inputs".into());
        }
        let venue_max = contract.limits.max_quantity / units.lot;
        let legal = |side: i8, room: i64| -> Result<Option<i64>> {
            if !self.config.mandate.allows_side(i64::from(side)) { return Ok(None); }
            self.margin_headroom_lots(account, side, room.min(venue_max).max(0))
        };
        // An amend holds max(old, new) and both prices until resolved.
        // Changing a bound price or growing its residual removes the whole
        // prepaid credit. If even current principal without that credit
        // exceeds free margin, no such amendment can pass the writer.
        let mut preserve_reserve = [false; 2];
        if let Some((health, margin, price)) = &account.funded_account
            && let Some(proof) = health.reserved_orders
            && margin.prepaid > 0
        {
            let held = self.ledger.position;
            let gross = i64::try_from(i128::from(high) - i128::from(low) + i128::from(held).abs())
                .map_err(|_| "amend gross overflow")?;
            let reserved = margin_reserve_atoms(gross, held, low, high).ok_or("amend reserve overflow")?;
            let additional = reserved.saturating_sub(margin.held_atoms).max(0);
            if contract.margin_requirement(contract.notional(*price, additional)?)? > margin.free() {
                preserve_reserve = proof.sides.map(|member| member.is_some());
            }
        }
        let fifo_ready = self.service_through_ms.map(|through|
            self.execution.can_start_entry(model.queue_filter_budget, through));
        let bid_lots = legal(1, lattice.end().saturating_sub(high / units.lot))?;
        let ask_lots = legal(-1, (low / units.lot).saturating_sub(*lattice.start()))?;
        // Both sides share one account. The directional lattices each
        // used the same free balance. Even ignoring exits, adverse fills
        // and any loss of prepaid credit, total gross must fit once.
        let joint_extra_lots = if let (Some(bid), Some(ask), Some((health, margin, price))) =
            (bid_lots, ask_lots, account.funded_account.as_ref())
        {
            let gross = i64::try_from(i128::from(high) - i128::from(low) + i128::from(self.ledger.position).abs())
                .map_err(|_| "joint gross overflow")?;
            let price = (*price).max(self.risk_marks(health)?[1]);
            let mut left = 0;
            let mut right = bid.saturating_add(ask).min((i64::MAX - gross) / units.lot);
            while left < right {
                let mid = right - (right - left) / 2;
                if margin.check_obligations(contract, price, gross + mid * units.lot, [0, 0]).is_ok() {
                    left = mid;
                } else {
                    right = mid - 1;
                }
            }
            Some(left)
        } else { None };
        let (_, funding_clock, (earliest_funding_ns, _)) =
            self.current_inventory_funding(now_ns)?;
        let funding_review_limit_ns = earliest_funding_ns.min(funding_clock.valid_until_ns.unwrap_or(now_ns));
        let next_command_id = self.next_command_id()?;
        let next_order_id = self.next_order_id()?;
        let economic_bbo = self.economic_bbo_at(now_ns)?;
        let scope = self.depth_evidence_at(now_ns, economic_bbo);
        let features = self.cut_features(model, market, economic_bbo, scope)?;
        let economic_wealth = account.funded_account.as_ref().map(|_| {
            self.economic_equity_at_account(economic_bbo)
                .and_then(crate::control::reward::positive_wealth)
        }).transpose()?;
        Ok((ControlInputs {
            display_bound: self.own_displayed_bounds()?,
            display_certain: self.own_displayed_certain()?,
            display_ambiguous: lower.is_some(),
            ladder_lots: self.control.as_ref().map(|c| i64::from(c.continuation.maximum_gross_lots)),
            previous_quotes: self.quote_seed,
            protective: self.exit_tier() == ExitTier::Reduce,
            protection_ns: self.delivery.protection_ns,
            pair_handoff: self.delivery.predict(self.control.as_ref()
                .map_or(funding_review_limit_ns, |ctl| Self::economic_review_deadline(ctl,funding_review_limit_ns))
                .saturating_sub(now_ns)),
            volume_rate: self.config.volume_progress.as_ref().and_then(|v| v.required_rate(self, now_ns)),
            now_ns,
            economic_wealth,
            isolated_basis: account.funded_account.as_ref()
                .and_then(|(health, _, _)| health.isolated_account)
                .map(|cut| cut.margin_basis(contract, self.ledger.position)).transpose()?,
            official_mark: mark,
            inventory_lots,
            touch,
            economic_bbo,
            depth: scope,
            book: &self.book,
            contract,
            tick_atoms: units.tick,
            lot_atoms: units.lot,
            memory_h,
            features,
            orders: self.execution.orders.values().cloned().collect(),
            pending: self.pending_commands().filter_map(|(command_id, intent)| {
                use crate::control::model::CommandOperation;
                let (key, operation, new_generation, post, amend) = match &intent.command.action {
                    Action::Post { key, side, price, lots } => {
                        (key, CommandOperation::Post, None, Some((*side, *price, *lots)), None)
                    }
                    Action::Cancel { key } => (key, CommandOperation::Cancel, None, None, None),
                    Action::Amend { key, new_generation, price, total_lots } => {
                        (key, CommandOperation::Amend, Some(*new_generation), None, Some((*price, *total_lots)))
                    }
                    Action::Reduce { .. } => return None,
                };
                let managed = self.orders.get(&key.id);
                let side = post.map(|(side, _, _)| side)
                    .or_else(|| managed.and_then(|order| i8::try_from(order.order.side).ok()));
                let Some(side @ (-1 | 1)) = side else {
                    return Some(Err("pending economic command has no Core order side"));
                };
                Some(Ok(crate::control::select::PendingCommand {
                    command_id,
                    order_id: key.id,
                    operation,
                    side,
                    booked_filled_lots: managed.map_or(0, |order| order.order.filled / units.lot),
                    fully_filled_generation: managed.filter(|order| {
                        order.order.terminal && order.order.filled == order.order.total
                    }).map(|order| order.generation),
                    order_generation: key.generation,
                    new_generation,
                    decision_ns: intent.decision_certificate.as_ref()
                        .map_or(intent.created_ns, |decision| decision.checked_ns),
                    attempted_ns: intent.attempted_ns,
                    sent_ns: intent.sent_ns,
                    waiting: intent.status == CommandStatus::Waiting,
                    post,
                    amend,
                }))
            }).collect::<std::result::Result<Vec<_>, _>>()?,
            // Protective reductions the Core holds unresolved (#PendingReduce):
            // unanswered Reduce commands and reduce-only orders still working.
            reductions: {
                let mut ids: std::collections::BTreeSet<u64> = self.pending_commands()
                    .filter(|(_, intent)| matches!(intent.command.action, Action::Reduce { .. }))
                    .map(|(id, _)| id).collect();
                let unresolved = ids.clone();
                ids.extend(self.active_orders().filter(|(_, managed)| managed.reduce_only).map(|(id, _)| *id));
                ids.into_iter().map(|command_id| {
                    let intent = self.commands.get(&command_id)
                        .ok_or("a working reduce-only order has no Core Reduce command")?;
                    let Action::Reduce { side, lots, limit } = intent.command.action else {
                        return Err("a reduce-only order's command is not a Reduce");
                    };
                    // Whole lots or an error, never a truncation.
                    let whole = |atoms: i64| if atoms % units.lot == 0 {
                        Ok(atoms / units.lot)
                    } else {
                        Err("a reduction's filled quantity is not whole lots")
                    };
                    let booked = self.orders.get(&command_id).map_or(0, |managed| managed.order.filled);
                    let unbooked = self.unsettled_terminal_ids().contains(&command_id)
                        .then(|| self.terminal_reports.get(&command_id)).flatten()
                        .map(|report| whole(report.filled.checked_sub(booked)
                            .filter(|&qty| qty >= 0).ok_or("terminal reduction below booked fills")?)).transpose()?;
                    Ok(crate::control::select::PendingReduce {
                        command_id, side, lots, limit_ticks: limit,
                        attempted_ns: intent.attempted_ns, sent_ns: intent.sent_ns,
                        booked_filled_lots: whole(booked)?, unbooked_filled_lots: unbooked,
                        resolved: !unresolved.contains(&command_id),
                    })
                }).collect::<std::result::Result<Vec<_>, _>>()?
            },
            reachable_inventory_lots: [low / units.lot, high / units.lot],
            unallocated: self.unallocated_inventory_lots().map_err(|reason| reason.to_string()),
            joint_extra_lots,
            fifo_ready,
            preserve_reserve,
            bid_lots,
            ask_lots,
            amend_allowed: contract.capabilities.amend_loses_priority,
            cancel_allowed: contract.capabilities.cancel,
            money_per_lot_tick,
            request_headroom: self.pending_command_headroom().min(u32::MAX as usize) as u32,
            request_windows: {
                // The cost of one economic Post, Cancel and Amend in a
                // dimension (an economic cancel is a ws-fapi one); a
                // dimension none of them spends needs no baseline (it
                // constrains no economic command).
                let costs = |dimension: &str| ["place", "ws_cancel", "amend"].map(|kind| self.requests.command_costs.get(kind)
                    .and_then(|costs| costs.get(dimension)).copied().unwrap_or(0));
                self.requests.budget.window_states(|dimension| costs(dimension) != [0; 3])
                    .map(|states| states.into_iter().map(|state| {
                        crate::control::select::RequestWindow { costs: costs(&state.dimension), state }
                    }).collect()).map_err(|reason| reason.to_string())
            },
            earliest_funding_ns,
            funding_review_limit_ns,
            next_order_id,
            next_command_id,
        }, depth_until.min(mark_until)))
    }
    /// Incremental opening-margin ceiling for one signed side. Reducing
    /// orders consume no new capital until their fills cross through flat;
    /// candidate and combined-order legality are checked at their actual prices.
    fn margin_headroom_lots(
        &self,
        account: &ControlAccountCut,
        side: i8,
        maximum_lots: i64,
    ) -> Result<Option<i64>> {
        let Some((margin, price)) = account.margin() else {
            return Ok(None);
        };
        let contract = &self.config.contract;
        let lot = contract.units().lot;
        let position = self.ledger.position;
        let (mut lower, mut upper) = (0, maximum_lots);
        while lower < upper {
            let middle = upper - (upper - lower) / 2;
            let quantity = middle.checked_mul(lot).ok_or("margin headroom quantity overflow")?;
            let need = contract.opening_order_margin(position, side, quantity, price)?;
            if need == 0 || need <= margin.free() {
                lower = middle;
            } else {
                upper = middle - 1;
            }
        }
        Ok(Some(lower))
    }
    /// Modeled economic margin of the booked position and known working
    /// orders, in money atoms. A pending change leaves the venue state
    /// ambiguous and cannot qualify a realized capital-dual observation.
    pub fn occupied_margin_at(&self, price: i64) -> Result<Option<i128>> {
        if self.pending_commands().next().is_some() || !self.position_confirmed
            || self.unallocated_inventory_lots()? != [0, 0]
        {
            return Ok(None);
        }
        let contract = &self.config.contract;
        let position = self.ledger.position;
        let mut working = [None; 2];
        for (_, managed) in self.active_orders() {
            let order = &managed.order;
            if order.pending != Pending::None { return Ok(None); }
            if managed.reduce_only { continue; }
            let side = usize::from(order.side < 0);
            if working[side].is_some() { return Ok(None); }
            working[side] = Some((order.side as i8, order.total - order.filled, managed.price));
        }
        crate::control::reward::economic_margin_atoms(
            contract, position, price, working.into_iter().flatten().map(Ok),
        ).map(Some)
    }
    /// Whether the command spends the authorization's request rate: an
    /// economic Post, Amend or Cancel. A protective Reduce is sent under the
    /// independent protection authority and is not a priced request.
    pub fn is_economic_command(&self, command_id: u64) -> Result<bool> {
        let intent = self.commands.get(&command_id).ok_or("unknown command")?;
        Ok(!matches!(intent.command.action, Action::Reduce { .. }))
    }
    /// The fill forecasts of `decision`'s chosen plan (Keep when none was
    /// chosen), formed at this state, the cut the decision read, off the
    /// decision path (final design §6.3, §12): the labels' frozen
    /// forecasts. The decision's model and publication must be this
    /// state's; the work is the publication's solver bound and half the
    /// decision's review span (`ResourceLimitedWork::budget`). A failure
    /// leaves their forecasts missing and never reaches the decision.
    pub fn decision_fill_forecasts(
        &self,
        decision: &crate::control::select::Decision,
        check_solver_resources: fn(usize) -> Result<()>,
    ) -> Result<crate::control::select::FillForecastOutcome> {
        let started = std::time::Instant::now();
        let CompatibleRelease { model, control, account, memory_h, .. } = self.compatible_release(decision.now_ns)?;
        if control.model_sha256 != decision.model_sha256 {
            return Err("the decision's model is not this cut's".into());
        }
        if control.sha256()? != decision.basis_sha256 {
            return Err("the decision's publication is not this cut's".into());
        }
        let market = self.market.as_deref().ok_or("no market state")?;
        let (inputs, _) = self.control_inputs_for_model(model, market, decision.now_ns, &account, memory_h)?;
        use crate::control::inventory::{ResourceLimitedWork, ResourceRefusal, SolverWork};
        use crate::control::select::{FillForecastOutcome, ForecastRefusal, fill_exposures_of_decision};
        // The exposure is known before any moment solve. Never recreate
        // inputs or infer a different release after a solver refusal.
        let mut outcome = FillForecastOutcome {
            orders: fill_exposures_of_decision(&inputs, decision)?,
            joint: None,
            corrected_error: None,
            base_error: None,
            queue_states: 0,
        };
        if outcome.orders.is_empty() { return Ok(outcome); }
        let mut work = ResourceLimitedWork::new(
            control.continuation.inventory_boundary.maximum_solver_work,
            check_solver_resources, started,
            ResourceLimitedWork::budget(decision.now_ns, decision.review_ns),
        )?;
        let before = work.refusals();
        if let Err(error) = crate::control::decide::forecasts(
            &self.surface, &inputs, model, &mut outcome, &mut work,
        ) {
            let cause = match work.refusals().since(before) {
                Some(ResourceRefusal::Work) => ForecastRefusal::Work,
                Some(ResourceRefusal::Memory) => ForecastRefusal::Memory,
                None => ForecastRefusal::Law,
            };
            outcome.corrected_error = Some((cause, error));
        }
        Ok(outcome)
    }

    /// Resolve the current published action at this cut. Without a current
    /// economic control nothing is quoted.
    ///
    /// `core_cut` is the Core WAL record after which this state was formed
    /// (`Engine::shared_cut`): the decision's Core epoch.
    pub fn decide(
        &self, now_ns: u64, core_cut: crate::control::model::Watermark,
        check_solver_resources: fn(usize) -> Result<()>,
    ) -> Result<DecisionRecord> {
        let started = std::time::Instant::now();
        // The one compatible Model+Value release, read once (§6.2).
        let release = self.compatible_release(now_ns)?;
        let model = release.model;
        self.check_model_contract(model)?;
        self.check_model_available()?;
        if !self.model_cuts_verified {
            return Err("Unknown: installed model requires WAL cut verification".into());
        }
        let market = self.market.as_ref().ok_or("no market state")?;
        let account = release.account;
        let execution_signature = self.execution_signature()?;
        let pending_command_headroom = self.pending_command_headroom();
        let economic_observation = self.economic_observation_with_headroom(pending_command_headroom)?;
        if !self.control_cuts_verified {
            return Err("Unknown: installed control requires WAL cut verification".into());
        }
        let (inputs, market_until) = self.control_inputs_for_model(model, market, now_ns, &account, release.memory_h)?;
        let epochs = crate::control::snapshot::EpochTrace::of(
            core_cut.clone(), release.model_install.clone(), release.control.model_sha256.clone(), release.control,
        )?;
        let decision = {
            let control = release.control;
            let deadline = Self::economic_review_deadline(control, inputs.funding_review_limit_ns);
            // The decision holds while its cut applies: until the market
            // facts it read lapse or a calendar node (`deadline`); a new
            // relevant event supersedes it earlier. Certificate, send limit,
            // labels and compute budget all use this.
            let review_ns = market_until.min(deadline);
            // The legal domain's candidate-independent parts, once per
            // decision (`check_live_plan`).
            let risk = self.plan_risk_cut(now_ns, account.depth, account.funded_account.map(|(health, _, _)| health));
            // The input builder already proved both freshness deadlines.
            // Overlay-dependent support and individual prices remain local.
            let maker = MakerMarket {
                freshness: Ok(()),
                touch: inputs.economic_bbo.map(|t| ([t.bid, t.ask], inputs.depth))
                    .ok_or_else(|| "Unknown: missing current Maker BBO".into()),
                band: inputs.contract.price_band.as_ref().map(|b| b.quote_bounds(inputs.official_mark)),
            };
            let overlay = std::cell::RefCell::new((
                Vec::new(), Vec::new(),
            ));
            crate::control::select::optimize_live_quotes(
                &inputs, model, control, &self.surface, &epochs, review_ns, started, check_solver_resources,
                |plan, review_ns, work| {
                    let mut buffers = overlay.borrow_mut();
                    let (overlay, certain) = &mut *buffers;
                    self.check_live_plan(
                        plan, now_ns, review_ns, model, &account.obligations, &risk, &maker, (overlay, certain), work,
                    )
                },
            )?
        };
        let review_ns = decision.review_ns;
        let mut plan = Plan::default();
        let mut certificate = None;
        if let Choice::Candidate(index) = decision.choice {
            let chosen = &decision.evaluated[index];
            plan = chosen.candidate.plan.clone();
            certificate = Some(DecisionCertificate {
                model_sha256: decision.model_sha256.clone(),
                basis_sha256: decision.basis_sha256.clone(),
                decision_sha256: crate::joint::controller::fingerprint(&decision)?,
                checked_ns: now_ns,
                expires_ns: review_ns,
                risk_increasing: chosen.candidate.risk_increasing,
                core_cut: core_cut.clone(),
            });
        }
        let working_transition_cut = (!plan.commands.is_empty())
            .then(|| self.working_transition_cut_from(&execution_signature, &economic_observation))
            .transpose()?;
        let reevaluate_ns = Self::next_window_reset_ns(&inputs, now_ns)
            .map_or(review_ns, |reset| reset.min(review_ns));
        Ok(DecisionRecord {
            reevaluate_ns,
            sequence: self.sequence,
            epochs,
            decision,
            plan,
            certificate,
            review_ns,
            execution_signature,
            economic_observation,
            working_transition_cut,
            service_identity_sequence: self.service_identity.as_ref().map(|identity| identity.sequence),
        })
    }
}
