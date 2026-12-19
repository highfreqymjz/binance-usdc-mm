use super::*;

impl Session {
    /// The decision at this cut (final design §9, §14.2, §14.3): protection
    /// first, then the controller when a review is due. The decision is a
    /// journaled record; a refusal is a note, never a fabricated action.
    pub(super) fn observe_model(
        &self,
        engine: &mut Engine,
        source: Option<&ReviewSource>,
        now_ns: u64,
        mode: Review,
    ) -> Result<()> {
        let evaluate_economics = mode != Review::Protect;
        let trigger = source.map(|source| source.name.as_str());
        let ingress_receive_ns = source.and_then(|source| source.ingress_receive_ns);
        // A turn that does not reach a due review (a blocker, no review due)
        // ends the wait measured for the next decision.
        let due_before = if evaluate_economics {
            self.next_review_ns.set(None);
            self.decision_due_ns.take()
        } else { None };
        // A recovery wait may suppress all economic reviews. Its timer
        // must never extend a resting-only exposure proof.
        let has_prefix = self.retained.borrow().is_some();
        if has_prefix {
            let state = engine.state();
            if state.active_orders().len() == 0 || state.health.is_some() {
                self.retained.borrow_mut().take();
            } else if let Err(reason) = self.resting_risk(state, now_ns) {
                let config = self.model.as_ref().ok_or("missing protection configuration")?;
                let ttl = Self::cancel_ttl_ns(engine, config)?;
                engine.prepare_protective_cancels(ttl, now_ns, reason)?;
                return Ok(());
            }
        }
        let Some(config) = &self.model else {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns, "Unknown: model lifecycle is unavailable");
            }
            return Ok(());
        };
        if engine.state().model.is_none() {
            // A missing estimator cannot justify leaving an inherited
            // resting order unmanaged. Core still resolves UNKNOWN first.
            if engine.state().active_orders().len() != 0 {
                let ttl = Self::cancel_ttl_ns(engine, config)?;
                engine.prepare_protective_cancels(ttl, now_ns, "missing installed model".into())?;
            }
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns, "Unknown: no installed market and execution model");
            }
            return Ok(());
        }
        let cancel_ttl_ns = Self::cancel_ttl_ns(engine, config)?;
        engine.configure_feedback_protection(cancel_ttl_ns, now_ns)?;
        let state = engine.state();
        if let Some(reason) = state.model_fault.as_deref().or(state.model_unavailable.as_deref())
        {
            if evaluate_economics {
                self.record_unknown_with_prefix(engine, trigger, now_ns, "Unknown: ", reason);
            }
            engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, reason.to_owned())?;
            return Ok(());
        }
        if !state.authority_faults.is_empty() {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns,
                    &format!("Unknown: authority facts unavailable: {:?}", state.authority_faults));
            }
            engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, "authority facts unavailable".into())?;
            return Ok(());
        }
        // Authority faults require protection even without a control snapshot.
        let unavailable = match state.control.as_ref() {
            None => Some("Unknown: no applicable economic control snapshot"),
            Some(control) if evaluate_economics && !control.covers(now_ns) =>
                Some("Unknown: local operating publication expired or not yet active"),
            Some(_) => None,
        };
        if !evaluate_economics || unavailable.is_some() {
            if evaluate_economics && let Some(reason) = unavailable {
                self.record_statistical_unknown(engine, trigger, now_ns, reason);
            }
            if state.active_orders().len() != 0
                && let Err(risk_error) = self.resting_risk(state, now_ns)
            {
                engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, risk_error)?;
            }
            return Ok(());
        }
        if !self.review_due(engine, trigger, now_ns)? { return Ok(()); }
        self.economic_blocker.borrow_mut().take();
        crate::stage_marks::stamp(crate::stage_marks::Mark::Observe);
        let due_ns = due_before.unwrap_or(now_ns);
        self.decision_due_ns.set(Some(due_ns));
        let sequence = engine.state().sequence;
        // The economic search runs on a worker thread over an immutable state
        // snapshot; the event thread only submits a due review and applies a
        // finished record through the ordinary Decision event, which binds
        // the cut it was evaluated at (`Engine::apply_decision`).
        let finished = {
            let mut worker = self.decision_worker.0.borrow_mut();
            let worker = match worker.as_mut() {
                Some(worker) => worker,
                None => worker.insert(DecisionWorker::start(self.waker.clone(), self.service_clock)?),
            };
            // A scheduler turn can submit at a service timestamp newer
            // than the last committed fact. An urgent private review at
            // State::clock_ns may then precede that cut. Leave its result
            // in the single-slot channel until the writer catches up.
            // Never advance the writer or change the worker timestamp.
            if let Some(at) = worker.submitted_ns.filter(|at| *at > now_ns) {
                self.next_review_ns.set(Some(at));
                return Ok(());
            }
            // A result that finished while no review was due can wait here
            // past its cut's review (the per-source validity of the facts it
            // read); it can no longer bind, so drop it and value the current
            // cut instead.
            // Coalesce intervening publications into one fresh worker cut.
            // Never journal an old model's plan under a new certificate.
            let finished = worker.poll()?;
            let obsolete = finished.as_ref().and_then(|job| job.evaluated.as_ref().ok())
                .and_then(|record| {
                    let r = record.value();
                    if now_ns >= r.review_ns {
                        Some("Unknown: decision cut expired before application")
                    } else if engine.state().market.as_ref().is_some_and(|m|
                        m.model_sha256 != r.decision.model_sha256)
                    {
                        Some("Unknown: decision model superseded before application")
                    } else {
                        None
                    }
                });
            match (finished, obsolete) {
                (Some(finished), Some(reason)) => {
                    self.decision_notes.borrow_mut().push(DecisionNote {
                        evaluated_hawkes: finished.evaluated_hawkes,
                        sequence,
                        wal_sequence: engine.wal_sequence(),
                        now_ns,
                        trigger: None,
                        elapsed_ns: finished.elapsed_ns,
                        record: None,
                        refusal: Some(reason.into()),
                        superseded: true,
                        cut_ns: finished.cut_ns,
                        cut_to_proposal_ns: finished.cut_to_proposal_ns,
                        cut_to_diff_ns: finished.cut_to_diff_ns,
                        ingress_receive_ns: finished.ingress_receive_ns,
                        applied_at_ns: None,
                        due_ns: due_ns.min(finished.cut_ns),
                        blocked: false,
                    });
                    if mode == Review::Evaluate {
                        self.submit_cut(worker, engine, now_ns, ingress_receive_ns, due_ns)?;
                    }
                    None
                }
                (Some(finished), None) => Some(finished),
                (None, _) => {
                    if mode == Review::Evaluate && worker.submitted_ns.is_none() {
                        self.submit_cut(worker, engine, now_ns, ingress_receive_ns, due_ns)?;
                    }
                    None
                }
            }
        };
        let Some(FinishedDecision { evaluated_hawkes, sequence: evaluated_sequence, cut_ns: evaluated_ns, evaluated, elapsed_ns,
            cut_to_proposal_ns: finished_cut_to_proposal_ns,
            cut_to_diff_ns,
            ingress_receive_ns: evaluated_receive_ns }) = finished else { return Ok(()) };
        // Core also treats a new WAL sequence at an equal clock as
        // deferred. A superseded result must not fault the new model.
        let deferred = evaluated_ns < now_ns || evaluated_sequence < sequence;
        // The record's journal form was encoded by the worker: the event
        // thread applies it and links it into the chain. The record itself
        // is shared, not copied, by the event, the state and the note.
        // A worker refusal describes its input state. A binding fault
        // raised by the current writer still belongs to the current state.
        let obsolete_worker_error = evaluated_sequence < sequence && evaluated.is_err();
        // Every prepared economic cut fingerprints *all* active orders.
        // A second decision's Prepare mutates Pending before the first
        // Attempt clears WAL, invalidating both cuts. Serialize only this
        // writer mutation, never valuation, peers in one plan, independent
        // protection or the wait for a venue response after handoff.
        let has_commands = evaluated.as_ref().is_ok_and(|r| !r.value().plan.commands.is_empty());
        let preview = quote_read_only() && evaluated.as_ref().is_ok_and(|r|
            r.value().plan.commands.iter().any(|command| matches!(command.action,
                mm_core::joint::control::Action::Post { .. } | mm_core::joint::control::Action::Amend { .. })));
        let handoff_conflict = has_commands && !preview
            && engine.state().pending_commands().any(|(_,i)| {
                use mm_core::engine::CommandStatus;
                i.is_ordinary() && i.prepared_working_cut.is_some() && i.sent_ns.is_none()
                    && matches!(i.status, CommandStatus::Prepared | CommandStatus::Attempted)
            });
        let result = evaluated.and_then(|evaluated| {
            if handoff_conflict {
                return Err("economic preparation awaiting prior socket handoff".to_owned());
            }
            if preview {
                engine.inspect_decision(&evaluated, now_ns)?;
            } else {
                engine.commit_decision(&evaluated, now_ns)?;
            }
            Ok(std::sync::Arc::clone(evaluated.value()))
        });
        let applied_at_ns = if result.is_ok() && !preview {
            self.service_clock.and_then(DecisionClock::now_ns)
        } else {
            None
        };
        let mut superseded = false;
        let result = match result {
            // A deferred record that no longer binds (an order or command
            // changed, or it aged past freshness) is dropped, not a fault.
            Err(reason) if (deferred && (reason.starts_with("decision does not bind")
                || reason.starts_with("deferred decision")))
                || (obsolete_worker_error && reason.starts_with("control snapshot belongs")) => {
                superseded = true;
                Err(format!("Unknown: deferred decision superseded: {reason}"))
            }
            other => other,
        };
        let mut note = DecisionNote {
            evaluated_hawkes,
            sequence,
            wal_sequence: engine.wal_sequence(),
            now_ns,
            trigger: trigger.map(str::to_owned),
            elapsed_ns,
            record: None,
            refusal: None,
            superseded,
            cut_ns: evaluated_ns,
            cut_to_proposal_ns: finished_cut_to_proposal_ns,
            cut_to_diff_ns,
            ingress_receive_ns: evaluated_receive_ns,
            applied_at_ns,
            due_ns: due_ns.min(evaluated_ns),
            blocked: handoff_conflict,
        };
        // Only an applied record ends the wait: a superseded or refused
        // search leaves the current cut still to be valued since `due_ns`.
        self.decision_due_ns.set(result.is_err().then_some(due_ns));
        match result {
            Ok(record) if preview => {
                note.record = Some(record);
            }
            Ok(record) => {
                let mut origins = self.command_receive_ns.borrow_mut();
                origins.retain(|id, _| engine.state().commands.get(id).is_some_and(|intent| {
                    matches!(intent.status, mm_core::engine::CommandStatus::Waiting
                        | mm_core::engine::CommandStatus::Prepared)
                }));
                if let Some(receive_ns) = evaluated_receive_ns {
                    for command in &record.plan.commands {
                        origins.insert(command.id, receive_ns);
                    }
                }
                crate::stage_marks::stamp(crate::stage_marks::Mark::Decide);
                self.decisions.set(self.decisions.get() + 1);
                match record.decision.choice {
                    mm_core::control::select::Choice::Quote { .. } | mm_core::control::select::Choice::Cancel { .. } => {
                        self.decisions_chosen.set(self.decisions_chosen.get() + 1);
                        if !record.plan.commands.is_empty() {
                            crate::stage_marks::stamp(crate::stage_marks::Mark::Plan);
                            crate::stage_marks::stamp(crate::stage_marks::Mark::Admit);
                        }
                    }
                    mm_core::control::select::Choice::Unknown(_) => {
                        self.decisions_unknown.set(self.decisions_unknown.get() + 1);
                    }
                }
                note.record = Some(record);
            }
            Err(reason) => {
                if !handoff_conflict {
                    self.decision_refusals.set(self.decision_refusals.get() + 1);
                }
                // A record that cannot bind the cut is a kernel fault; every
                // other refusal (coverage, support, warm-up, account facts)
                // leaves the state as it is and is reported.
                if reason.starts_with("decision does not bind") || reason.starts_with("control snapshot belongs") {
                    engine.apply(Event::ModelFault { reason: reason.clone() })?;
                }
                if engine.state().active_orders().len() != 0
                    && let Err(risk_error) = self.resting_risk(engine.state(), now_ns)
                {
                    engine.prepare_protective_cancels(cancel_ttl_ns, now_ns, risk_error)?;
                }
                note.refusal = Some(reason);
            }
        }
        // A refusal on the unchanged cut must not wake itself forever.
        // New ingress, a superseding cut or a normal scheduler turn retries.
        // A newly prepared command already has a scheduler consumer. Do
        // not search the same cut again before its first dispatch.
        let prepared = !preview && note.record.as_ref().is_some_and(|r| !r.plan.commands.is_empty());
        let resubmit = !prepared && !handoff_conflict && ((!preview && note.record.is_some())
            || superseded || engine.state().sequence != evaluated_sequence);
        self.decision_notes.borrow_mut().push(note);
        if !resubmit || mode == Review::Drain { return Ok(()); }
        // Refill (#407 K7): when the applied record no longer binds the
        // current cut, or a fill, terminal state or other effective change
        // arrived while it was searched, a decision is due now. Value the
        // current cut at once instead of waiting for the next event.
        if engine.state().model.is_some() && self.review_due(engine, trigger, now_ns)?
            && let Some(worker) = self.decision_worker.0.borrow_mut().as_mut()
            && worker.submitted_ns.is_none()
        {
            self.submit_cut(worker, engine, now_ns, ingress_receive_ns, self.decision_due_ns.get().unwrap_or(now_ns))?;
            if self.decision_due_ns.get().is_none() {
                self.decision_due_ns.set(Some(now_ns));
            }
        }
        Ok(())
    }
    /// Submit the current state with its Core cut (`Engine::shared_cut`) to
    /// the search. A state the writer cannot name a WAL record for is not
    /// decided this turn: an Unknown note, never a session error.
    fn submit_cut(
        &self, worker: &mut DecisionWorker, engine: &Engine, now_ns: u64, ingress_receive_ns: Option<u64>, due_ns: u64,
    ) -> Result<()> {
        match engine.shared_cut() {
            Ok(cut) => worker.submit(cut, now_ns, ingress_receive_ns, self.service_clock),
            Err(reason) => {
                self.decision_notes.borrow_mut().push(DecisionNote {
                    evaluated_hawkes: None,
                    sequence: engine.state().sequence,
                    wal_sequence: engine.wal_sequence(),
                    now_ns,
                    trigger: None,
                    elapsed_ns: 0,
                    record: None,
                    refusal: Some(format!("Unknown: no Core cut for the decision: {reason}")),
                    superseded: false,
                    cut_ns: now_ns,
                    cut_to_proposal_ns: None,
                    cut_to_diff_ns: None,
                    ingress_receive_ns,
                    applied_at_ns: None,
                    due_ns,
                    blocked: false,
                });
                Ok(())
            }
        }
    }
}
