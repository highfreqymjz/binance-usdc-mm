use super::*;

impl State {
    /// Each live commit applies the event and its nested
    /// transitions, with every fact and nested event it carries, then the
    /// state derived from the committed facts, once (final design §6.1
    /// `core.update_once`, §7: 事件解码/事实只处理一次).
    pub(super) fn apply_committed(&mut self, event: &Event, withdraw: &mut Option<u64>) -> Result<()> {
        if let Event::EvidenceRun { frames, applied_ns } = event {
            return self.apply_quotes(frames, applied_ns);
        }
        self.settled_native_terminals.clear();
        if let Event::CalibrationIndexBudget { bytes_per_index } = event {
            if *bytes_per_index > Self::MAX_CALIBRATION_INDEX_BYTES {
                return Err("calibration index budget exceeds its allocation limit".into());
            }
            // This record advances the committed cut without changing any
            // market, execution or account input to a decision.
            self.sequence = self.sequence.checked_add(1).ok_or("core state sequence overflow")?;
            self.service_stop = None;
            self.calibration_index_budget = (*bytes_per_index > 0).then_some(*bytes_per_index);
            return Ok(());
        }
        // A public frame that this record applies (not a duplicate or a
        // repetition): its source sequence advances.
        let public_frame = match event {
            Event::EvidenceApplied { frame, applied_ns, public_transport: true } => Some((
                frame, *applied_ns, self.source_sequences.get(&frame.source).map(|(sequence, _)| *sequence),
            )),
            _ => None,
        };
        let from=self.clock_ns;
        let mut resting=[0i64;2];
        let tick=self.config.contract.units().tick;
        let top=self.current_book_ticker(from).ok().flatten().filter(|_|tick>0).map(|b|[b.bid,b.ask]);
        let mut distance=[None;2];
        for o in self.execution.orders.values().filter(|o|o.resting && !o.reduce_only && o.remaining_lots>0) {
            let s=usize::from(o.side<0);
            resting[s]=resting[s].saturating_add(o.remaining_lots);
            if let Some(b)=top {
                distance[s]=Some([1.,-1.][s]*(b[s] as f64/tick as f64-o.price_ticks as f64));
            }
        }
        // Capture the separate pre-report mid anchor. Fair forecasts
        // were already frozen by the admitted generation's decision.
        let receipt=match event {
            Event::EvidenceApplied{frame,..}|Event::EvidenceFrame(frame)
                if frame.facts.iter().any(|f|matches!(f,crate::input::Fact::Fill{..})) => {
                    let origin=frame.receive_ns;
                    let mid=(origin>=from).then(||self.public_mid(origin).ok().map(|v|v.0)).flatten();
                    let realtime = matches!(frame.source.as_str(),
                        "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE");
                    Some((self.ledger.clone(),origin,mid,realtime))
                }
            _=>None,
        };
        let before=self.ledger.position;
        { let _span=crate::joint::timing::REDUCE.start(); self.reduce_inner(event, withdraw)?; }
        if matches!(event,Event::ClockDiscontinuity {..}) {
            self.maker_valid_until_ns=[None;2];
            self.realized=Default::default();
        } else {
            self.realized.interval(from,self.clock_ns,before,self.ledger.position,
                self.config.contract.units().lot,resting,top.map(|_|distance));
        }
        let advanced = public_frame.filter(|(frame, _, before)|
            self.source_sequences.get(&frame.source).map(|(sequence, _)| *sequence) != *before);
        { let _span=crate::joint::timing::DERIVE.start(); self.derive_committed(advanced.is_some())?; }
        // Replaces the per-frame HealthSystem record: a pure function of this
        // event and the committed state after its derivation (it reads the
        // covariates' coverage).
        if let Some((frame, applied_ns, _)) = advanced
            && let Some(health) = crate::health::after_public_frame(self, &frame.source, frame.receive_ns, applied_ns)
        {
            self.system_health = Some(health);
        }
        let quality = advanced.is_some().then(|| self.observe_public_fair());
        let covered = match event {
            Event::Reconciliation(snapshot) | Event::ResumeReconciliation(snapshot)
                if snapshot.complete_fills && self.recovery.as_ref().is_some_and(|r| r.issues.is_empty()) => {
                snapshot.fill_history_ms.and_then(|[a,b]| {
                    let proof = self.current_exchange_clock(self.clock_ns)?;
                    Some((proof.exchange_clock_bounds_ns(a)?.1, proof.exchange_clock_bounds_ns(b)?.0))
                })
            }
            _ => None,
        };
        let closed = covered.is_some() || !self.settled_native_terminals.is_empty();
        if closed { self.realized.attribution.reconcile(&self.settled_native_terminals, covered); }
        let live = self.live_quality_keys();
        self.realized.attribution.acknowledge(live, self.clock_ns);
        if quality.is_some() || receipt.is_some() || closed {
            let cut = match quality {
                Some(observed) => observed,
                None => self.public_mid(self.clock_ns).ok(),
            };
            self.observe_quality(receipt,cut);
        }
        Ok(())
    }
    /// One event's transitions, with the frames of its ledger rows. Nested
    /// events of the same record enter here or at `apply_scoped`; neither
    /// derives state (`derive_committed`).
    pub(super) fn apply_inner(&mut self, event: &Event) -> Result<()> {
        self.reduce_inner(event, &mut None)
    }
    fn reduce_inner(&mut self, event: &Event, withdraw: &mut Option<u64>) -> Result<()> {
        let (cash_rows, trade_rows) = match event {
            Event::Cash { .. } => (1, 0),
            Event::Fill { .. } => (0, 1),
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) =>
                frame.facts.iter().fold((0, 0), |(cash, trades), fact| match fact {
                    crate::input::Fact::Cash { .. } => (cash + 1, trades),
                    crate::input::Fact::Fill { .. } | crate::input::Fact::ForcedFill { .. } => (cash, trades + 1),
                    _ => (cash, trades),
                }),
            _ => (0, 0),
        };
        if cash_rows != 0 { self.ledger.prepare_cash_frame(cash_rows)?; }
        if trade_rows != 0 { self.ledger.prepare_trade_frame(trade_rows)?; }
        // Capture the first actual answer, whether the private terminal
        // or the REST response wins the race. A later revision cannot
        // supply another observation. History and local withdrawals have
        // no command receive clock.
        let protection = match event {
            Event::ReceiptObserved { .. } => true,
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) =>
                frame.source == "private/ORDER_TRADE_UPDATE",
            _ => false,
        }.then(|| self.pending_commands().find_map(|(id, intent)| {
            if intent.origin != CommandOrigin::Protective
                || !matches!(intent.command.action, Action::Cancel { .. })
                || intent.status != CommandStatus::Attempted { return None; }
            let received = crate::learning::command_result_receive_ns(event, id)?;
            let sent = intent.sent_ns?;
            (received >= sent && sent >= intent.created_ns && received > intent.created_ns)
                .then(|| (id, received - intent.created_ns))
        })).flatten();
        self.reduce_event(event, false, withdraw)?;
        if let Some((id, delay)) = protection
            && let Some(intent) = self.commands.get(&id)
            && matches!(intent.status, CommandStatus::Confirmed | CommandStatus::Rejected)
            && let Some(receipt) = &intent.receipt
        {
            let cancelled = receipt.outcome == ReceiptOutcome::Accepted && receipt.terminal
                && receipt.filled < receipt.total;
            Arc::make_mut(&mut self.delivery).observe_protection(cancelled.then_some(delay));
        }
        if let Event::InstallModel { model, cuts_verified: true, .. }
            | Event::SwitchModel { model, cuts_verified: true, .. } = event
        {
            let installed = MarketCutReceipt::from_model(model);
            if self.market_cut_receipt.as_ref() != Some(&installed) {
                self.previous_market_cut_receipt = self.market_cut_receipt.replace(installed);
            }
        }
        Ok(())
    }
    /// The state derived from the committed facts after a whole record: the
    /// latched maintenance and exit coverage (final design
    /// §4.3, §6.5), the execution belief over the authoritative order and
    /// command facts (§6) and the market covariates (§5). Each follows its
    /// own inputs and is recomputed only when they changed.
    fn derive_committed(&mut self, public_advanced: bool) -> Result<()> {
        // A funded Maker cut already passed position_margin at this mark
        // and depth. Only Attempt/Sent can carry that proof into derivation.
        if self.ledger.position != 0
            && self.maker_funding.verified().is_none()
            && let Some(h) = &self.health
        {
            let margin = (|| -> Result<(i128, i128)> {
                let m = self.marked(h)?;
                let quantity = self
                    .ledger
                    .position
                    .checked_abs()
                    .ok_or("position overflow")?;
                let notional = self.config.contract.notional(m.mark_price, quantity)?;
                self.position_margin(&m, notional, &ExitDepth::default())
            })();
            match margin {
                Ok((own, needed)) if own < needed => {
                    self.halted.insert(MARGIN_CROSSING_HALT.into());
                }
                Err(_) => {
                    self.halted.insert(RISK_NUMERIC_HALT.into());
                }
                _ => {}
            }
        }
        // Event validation can read the cut before applying its mutations.
        self.invalidate_decision_inputs();
        // The execution belief follows the authoritative order and command
        // facts within the same transaction (final design §5).
        if self.model.is_some() {
            self.refresh_execution(public_advanced)?;
        } else {
            self.execution_inputs = None;
        }
        self.refresh_market()
    }
    pub(super) fn invalidate_decision_inputs(&mut self) {
        self.execution_signature_cache.take();
        self.economic_observation_cache.take();
        self.working_transition_cut_cache.take();
    }

    /// The facts of one evidence frame already validated for this
    /// instrument and not yet seen (`public_seen`): one entry for
    /// `EvidenceFrame` and `EvidenceApplied`, so each frame is validated once.
    pub(super) fn apply_frame(&mut self, frame: &crate::input::Frame, joint_frame: bool) -> Result<()> {
        let epoch = self.source_epochs.get(&frame.source).copied();
        if epoch.is_some_and(|held| held > frame.epoch) {
            return Err("canonical source epoch regression".into());
        }
        if let Some((sequence, hash)) = self.source_sequences.get(&frame.source) {
            if frame.sequence == *sequence && frame.evidence_hash == *hash {
                return Ok(());
            }
            if frame.sequence <= *sequence {
                return Err("duplicate/conflicting or backward input source".into());
            }
        }
        if epoch != Some(frame.epoch) {
            Arc::make_mut(&mut self.source_epochs).insert(frame.source.clone(), frame.epoch);
        }
        self.clock(frame.receive_ns)?;
        // Payload and source watermark belong to the same atomic frame.
        // The connector may append the watermark after its trade/depth.
        for fact in &frame.facts {
            if let crate::input::Fact::PublicObservation(o) = fact {
                let cursor = self.public_sources.entry(frame.source.clone()).or_default();
                if matches!(o.stream,crate::input::PublicStream::BookTicker|crate::input::PublicStream::DepthDelta)
                    && cursor.epoch!=o.epoch {self.public_prints.touch_history.clear(); self.spell=Default::default();}
                let previous_id = cursor.native_sequence;
                cursor.observe(o, frame.receive_ns)?;
                if cursor.identified_gap() && matches!(o.stream,crate::input::PublicStream::BookTicker|crate::input::PublicStream::DepthDelta) {
                    self.spell=Default::default();
                    self.public_prints.touch_history.clear();
                }
                // A missing mark has unknown price and size. No active entry
                // bridge may cross it, even after backfill or a source rebase.
                if o.stream == crate::input::PublicStream::AggregateTrade && !o.historical {
                    let valid = o.native_sequence.is_some() && cursor.prints_continuous();
                    let follows = valid && previous_id.and_then(|id| id.checked_add(1)) == o.native_sequence
                        && self.execution.continuous_prints.zip(o.transaction_ms)
                            .is_some_and(|((_, last), now)| last <= now);
                    if !follows {
                        self.spell=Default::default();
                        self.execution.invalidate_public_queues();
                        self.execution_inputs = None;
                    }
                    self.execution.continuous_prints = o.transaction_ms.filter(|_| valid).map(|now| {
                        let first = self.execution.continuous_prints.filter(|_| follows).map_or(now, |span| span.0);
                        (first, now)
                    });
                }
                match o.stream {
                    crate::input::PublicStream::DepthDelta => self.execution.depth_ms = o.transaction_ms,
                    crate::input::PublicStream::DepthSnapshot => {
                        self.execution.depth_ms = o.transaction_ms;
                        self.execution.depth_rebased = true;
                    }
                    crate::input::PublicStream::AggregateTrade if !o.historical => self.execution.print_ms = o.transaction_ms,
                    _ => {}
                }
            }
        }
        for fact in &frame.facts {
            use crate::input::Fact;
            let event = match fact {
                Fact::PublicObservation(_) => continue,
                Fact::FundingPosition { transaction_ms, .. } => {
                    if frame.source != "private/ACCOUNT_UPDATE" || *transaction_ms == 0 {
                        return Err("invalid private Funding position evidence".into());
                    }
                    continue;
                }
                Fact::AuthorityObservation(value) => {
                    Event::AuthorityObservation(value.clone())
                }
                Fact::FundingForecast(value) => Event::FundingForecast(value.clone()),
                Fact::FundingHistory(value) => {
                    if frame.source != "recovery/history"
                        || frame.facts.len() != 1
                        || value.requested_end_ms != frame.sequence
                        || value.since_ms > value.requested_end_ms
                        || [&value.regular, &value.special].into_iter().flatten().any(|range| {
                            range.settlements == 0 || range.minimum_rate_atoms > range.maximum_rate_atoms
                        })
                        || value.latest_regular.is_some_and(|settlement| {
                            settlement.mark_price_18.is_some_and(|price| price <= 0)
                                || !(value.since_ms..=value.requested_end_ms).contains(&settlement.settlement_ms)
                                || value.regular.as_ref().is_none_or(|range| {
                                    !(range.minimum_rate_atoms..=range.maximum_rate_atoms).contains(&settlement.rate_atoms)
                                })
                        })
                    {
                        return Err("invalid funding history recovery evidence".into());
                    }
                    self.funding_history = Some(value.clone());
                    continue;
                }
                Fact::ReferencePrice(price) => Event::ReferencePrice(price.clone()),
                Fact::OfficialMark(mark) => {
                    if mark.receive_ns != frame.receive_ns {
                        return Err("official mark frame clock mismatch".into());
                    }
                    Event::OfficialMark(mark.clone())
                }
                Fact::PublicTrade(trade) => {
                    if trade.receive_ns != frame.receive_ns {
                        return Err("public trade frame clock mismatch".into());
                    }
                    Event::PublicTrade(trade.clone())
                }
                Fact::HistoricalPublicTrade(trade) => {
                    if trade.receive_ns != frame.receive_ns {
                        return Err("historical public trade frame clock mismatch".into());
                    }
                    Event::HistoricalPublicTrade(trade.clone())
                }
                Fact::Ticker(ticker) => {
                    if ticker.receive_ns != frame.receive_ns {
                        return Err("ticker frame clock mismatch".into());
                    }
                    Event::Ticker(ticker.clone())
                }
                Fact::BookSnapshot(s) => Event::BookSnapshot(s.clone()),
                Fact::BookDelta(d) => {
                    self.apply_depth_fact(d)?;
                    continue;
                }
                Fact::BookInvalid(reason) => Event::BookInvalid {
                    reason: reason.clone(),
                },
                Fact::Fill { order_id, generation, trade } => Event::Fill {
                    order_id: *order_id,
                    generation: *generation,
                    trade: trade.clone(),
                },
                Fact::ForcedFill { trade } => {
                    let reason = trade.forced_close_reason.as_ref().ok_or("forced execution lacks its cause")?;
                    if !matches!(frame.source.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE" | "private/history")
                        || trade.native_trade_id.is_none()
                        || trade.execution_ms.is_none_or(|time| time == 0)
                        || trade.managed_order_id.is_some() || trade.managed_order_generation.is_some()
                        || self.ledger.lookup_trade(trade.id)?.is_some_and(|prior| prior.managed_order_id.is_some())
                    {
                        return Err("invalid authoritative forced execution".into());
                    }
                    let delta = book_execution(&mut self.ledger, &mut self.config, trade.clone())?;
                    self.halted.insert(reason.clone());
                    self.require_account_refresh();
                    self.last_decision = None;
                    if delta != 0 && self.model.is_some() {
                        self.apply_scoped(&Event::ModelFault {
                            reason: "exchange-initiated fill outside the reference execution law".into(),
                        }, joint_frame)?;
                    }
                    continue;
                }
                Fact::Receipt(r) => Event::Receipt(r.clone()),
                Fact::OrderTerminal {
                    order,
                    total,
                    filled,
                    status,
                    receipt,
                    transaction_ms,
                } => {
                    let native_zero_fill_ms = transaction_ms.filter(|_| {
                        frame.source == "private/ORDER_TRADE_UPDATE" && *filled == 0
                            && matches!(status.as_str(), "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH")
                    });
                    let native_positive_fill_ms = transaction_ms.filter(|_| {
                        frame.source == "private/ORDER_TRADE_UPDATE" && *filled > 0
                    });
                    if let Err(reason) = self.record_terminal_report(
                        TerminalReport {
                            order: order.clone(),
                            total: *total,
                            filled: *filled,
                            status: status.clone(),
                            receipt: receipt.clone(),
                            evidence: frame.evidence_hash.clone(),
                            native_zero_fill_ms,
                            native_positive_fill_ms,
                        },
                        joint_frame,
                    ) {
                        // A failed archive read or write is not conflicting
                        // venue evidence. Propagate it through the frame boundary.
                        if reason.starts_with(crate::history_file::STORAGE_ERROR) {
                            return Err(reason);
                        }
                        // Individual executions in this same batch
                        // remain authoritative even if its cumulative
                        // claim conflicts with an earlier report. The
                        // WAL retains both reports for reconciliation.
                        self.require_account_refresh();
                        self.apply_inner(&Event::ModelFault {
                            reason: format!("terminal evidence conflict: {reason}"),
                        })?;
                    }
                    continue;
                }
                Fact::Cash {
                    id,
                    delta,
                    residual,
                    capital,
                    ..
                } => {
                    if frame.source == "private/history"
                        && self.ledger.lookup_cash(id)? == Some((*delta, *residual, *capital))
                    {
                        // The historical row still supplies the native income
                        // time to the observer. The ledger already has its cash.
                        continue;
                    }
                    Event::Cash {
                        id: id.clone(),
                        delta: *delta,
                        residual: *residual,
                        capital: *capital,
                    }
                },
                Fact::Health(h) => {
                    if h.observed_ns != frame.receive_ns {
                        return Err("health frame clock mismatch".into());
                    }
                    Event::Health(h.clone())
                }
                Fact::SystemHealth(h) => Event::HealthSystem {
                    health: h.clone(),
                    receive_ns: frame.receive_ns,
                },
                Fact::RequestCounters { time, counters } => Event::RequestCounters {
                    time: *time,
                    counters: counters.clone(),
                },
                Fact::Deadman {
                    generation,
                    countdown_ms,
                } => Event::DeadmanConfirmed {
                    now_ns: frame.receive_ns,
                    generation: *generation,
                    countdown_ms: *countdown_ms,
                },
            };
            self.apply_scoped(&event, joint_frame)?;
        }
        if self.market.is_some()
            && self.model_unavailable.is_none()
            && self.has_model_input_gap()
        {
            self.apply_inner(&Event::ModelUnavailable {
                reason:
                    "identified public trade history gap; the market memory is re-formed on recovery"
                        .into(),
                now_ns: frame.receive_ns,
            })?;
        }
        self.source_receive_ns
            .insert(frame.source.clone(), frame.receive_ns);
        self.source_sequences.insert(
            frame.source.clone(),
            (frame.sequence, frame.evidence_hash.clone()),
        );
        Ok(())
    }
    pub(super) fn clear_control(&mut self) {
        self.control = None;
        self.control_cuts_verified = false;
        self.last_decision = None;
    }

    // Only release publication state. Continuity, fault and execution
    // evidence have separate lifetimes determined by the triggering event.
    pub(super) fn clear_publication(&mut self) {
        self.clear_control();
        self.model = None;
        self.model_install = None;
        self.model_cuts_verified = false;
        self.model_since_ns = None;
        self.market = None;
        self.market_inputs = None;
    }

    pub(super) fn rebase_public_sources(&mut self) {
        self.spell=Default::default();
        self.public_sources = self.public_sources.iter().map(|(key, source)| {
            let mut source = source.clone();
            source.rebase_origin();
            (key.clone(), source)
        }).collect();
    }

    /// Only after execution settles. Retain command certificates, ledger,
    /// exposure, identity high-water marks and protective obligations.
    pub(super) fn retire_quote_state(&mut self) {
        self.execution = Default::default();
        self.execution_inputs = None;
        self.calibration_index_budget = None;
        self.market_cut_receipt = None;
        self.previous_market_cut_receipt = None;
        self.control_withdrawn_through_ns = None;
        self.clear_publication();
        self.model_fault = None;
        self.model_unavailable = None;
        self.replacement_market = None;
        self.carried_memory = None;
        self.delivery = Default::default();
        self.pair_withdrawals.clear();
        self.public_prints.restart(self.sequence.saturating_add(1));
    }
}
