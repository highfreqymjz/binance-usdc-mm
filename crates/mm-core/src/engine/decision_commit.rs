use super::*;

impl State {
    pub(crate) fn decision_basis_sha256(&self, now_ns: u64) -> Result<String> {
        self.current_publication(now_ns)?.sha256()
    }
    /// Apply a committed decision record at `now_ns`.
    pub(super) fn apply_decision(&mut self, record: &Arc<DecisionRecord>, now_ns: u64) -> Result<()> {
        self.clock(now_ns)?;
        let model = self.model.clone().ok_or("decision without an installed model")?;
        let execution_signature = self.execution_signature()?;
        // A decision evaluated off the event thread binds the earlier cut it
        // was evaluated at: no order or command changed since (same execution
        // signature), the cut is no older than the model's market freshness,
        // and the record's own economic and working cuts stand for that cut.
        // Every account, risk and legality check below uses the current state.
        let evaluated_ns = record.decision.now_ns;
        // The same cut: evaluated on this very state at this very time, so
        // every input it read is the one this state gives. Otherwise the
        // record binds its own earlier cut by the rule above, whether time
        // or only unrelated WAL records came between (one rule for both: a
        // record evaluated at the present time is not held to a stricter
        // identity than one evaluated earlier).
        let same_cut = evaluated_ns == now_ns && record.sequence == self.sequence;
        let deferred = !same_cut;
        // Its cut's market applicability is its review (`review_ns`, the
        // per-source validity of the facts it read), checked below.
        if record.sequence > self.sequence {
            return Err(format!("deferred decision is ahead of the state: sequence {} of {}",
                record.sequence, self.sequence));
        }
        if !crate::control::model::is_sha256(&record.economic_observation) {
            return Err("invalid decision economic observation digest".into());
        }
        // A deferred record binds its own observation. Do not hash the
        // current account and order beliefs merely to discard the result.
        let observation = same_cut.then(|| self.economic_observation()).transpose()?;
        let unbound = if evaluated_ns > now_ns {
            Some("evaluation time")
        } else if record.decision.model_sha256 != model.sha256()? {
            Some("model")
        } else if record.review_ns <= now_ns {
            Some("review elapsed")
        } else if record.review_ns != record.decision.review_ns {
            Some("review")
        } else if record.reevaluate_ns > record.review_ns || record.reevaluate_ns <= evaluated_ns {
            Some("reevaluation")
        } else if record.execution_signature != execution_signature {
            Some("execution signature")
        } else if observation.as_ref().is_some_and(|current| current != &record.economic_observation) {
            Some("economic observation")
        } else {
            None
        };
        if let Some(part) = unbound {
            return Err(format!("decision does not bind the current cut: {part}").into());
        }
        let (control, account, memory_h) = self.publication_with_account(now_ns, deferred)?;
        if record.decision.basis_sha256 != control.sha256()? || record.review_ns > control.valid_until_ns {
            return Err("decision does not bind the current cut: control".into());
        }
        // The writer checked `epochs.core_cut` against its WAL before the
        // commit; the Model and Value epochs are this state's release.
        record.epochs.validate()?;
        let model_install = self.model_install.as_ref().ok_or("decision without a bound model installation")?;
        if record.epochs.model_sha256 != record.decision.model_sha256
            || record.epochs.control_sha256 != record.decision.basis_sha256
            || !record.epochs.binds(model_install, &record.decision.model_sha256, control)?
            || control.authorization_sha256 != self.authorization_identity()?
        {
            return Err("decision does not bind the current cut: epochs".into());
        }
        if self
            .last_decision
            .as_ref()
            .is_some_and(|last| record.decision.now_ns <= last.decision.now_ns)
        {
            return Err("decision did not advance physical time".into());
        }
        // On the same cut the decision derived its review
        // deadline and plan from exactly these inputs
        // (`decide`): they are not recomputed. A later cut
        // derives them again from the current state.
        let mut economic_until = record.decision.economic_until_ns.min(control.valid_until_ns);
        if same_cut && matches!(record.decision.choice, Choice::Quote { .. }) {
            let (_, clock, (funding, _)) = self.current_inventory_funding(now_ns)?;
            economic_until = economic_until.min(Self::economic_review_deadline(
                control, funding.min(clock.valid_until_ns.unwrap_or(now_ns)),
            ));
        }
        let mut point_identified = true;
        if deferred && (record.certificate.is_some() || matches!(record.decision.choice,Choice::Quote{..})) {
            let market = self.market.as_deref().ok_or("no market state")?;
            let (mut inputs, market_until) = self.control_inputs_for_model(&model, market, now_ns, &account, memory_h)?;
            economic_until = economic_until.min(Self::economic_review_deadline(control, inputs.funding_review_limit_ns));
            if record.review_ns > market_until.min(economic_until) {
                return Err("economic decision exceeds its review deadline".into());
            }
            if matches!(record.decision.choice,Choice::Quote{..}) {
                let original = record.decision.target.as_ref().ok_or("missing quote target")?;
                // Match dispatch: an unsigned vacancy cannot compete for
                // capital on revalidation. An incumbent still requires its
                // own renewal and retains its full reachable liability.
                use crate::control::quote::Side;
                let bound = [0,1].map(|s| original.deferred[s].is_none()
                    && (matches!(original.sides[s], Side::Quote { .. })
                        || inputs.orders.iter().any(|o|
                            o.remaining_lots > 0 && usize::from(o.side < 0) == s)));
                for s in 0..2 {
                    inputs.entry[s] &= bound[s];
                }
                let next = crate::control::select::current_target(&inputs,&model,&control.continuation,original.price_ticks)?;
                point_identified = !next.fair.partial_depth
                    && original.fair.excitation_dominant == next.fair.excitation_dominant;
                let changed = (0..2).any(|s| bound[s] && (
                    !next.sides[s].covers(original.sides[s])
                    || (original.eligibility[s] == crate::control::quote::Eligibility::RetainPriority
                        && original.eligibility[s] != next.eligibility[s])
                ));
                point_identified &= original.fair.horizon_ns == next.fair.horizon_ns;
                if changed {
                    return Err("deferred quote target changed".into());
                }
            }
            if record.decision.selected_plan(&inputs)? != record.plan {
                return Err("economic plan does not match the committed desired state".into());
            }
        }
        match &record.certificate {
            Some(certificate) => {
                if record.decision.intent_plan()? != record.plan
                    || certificate.pricing != MakerPricing::of(&record.decision)
                    || (certificate.risk_increasing && certificate.pricing.is_none())
                    || certificate.checked_ns != evaluated_ns
                    || certificate.expires_ns != record.review_ns
                    || certificate.model_sha256 != record.decision.model_sha256
                    || certificate.basis_sha256 != record.decision.basis_sha256
                    || certificate.decision_sha256
                        != crate::joint::controller::fingerprint(&record.decision)?
                    || record.plan.commands.is_empty()
                    || certificate.core_cut != record.epochs.core_cut
                {
                    return Err("decision certificate does not describe its plan".into());
                }
                {
                    let risk_increasing = record.plan.commands.iter().any(|command| {
                        matches!(command.action, Action::Post { .. } | Action::Amend { .. })
                    });
                    if certificate.risk_increasing != risk_increasing {
                        return Err("economic certificate misclassifies command risk".into());
                    }
                    self.check_economic_sides(&record.plan)?;
                    let Some(bound) = record.working_transition_cut.as_ref() else {
                        return Err("economic plan lacks a matching working cut".into());
                    };
                    let current = observation.as_ref().map(|economic|
                        self.working_transition_cut_from(&execution_signature, economic)
                    ).transpose()?;
                    if current.as_ref().is_some_and(|cut| cut != bound)
                    {
                        return Err("economic plan lacks a matching working cut".into());
                    }
                }
                if certificate.risk_increasing && self.config.mandate.operating.is_none() {
                    return Err("missing operating authorization".into());
                }
                let deadline = record.review_ns;
                let maker_deadline=if certificate.risk_increasing {
                    let proof=certificate.pricing.as_ref().ok_or("missing pricing evidence")?;
                    // New writes cannot spend an expired forecast. An accepted
                    // generation is independently reviewed without losing FIFO.
                    let end = super::maker_cutoff(deadline,economic_until,proof.cancel_ns)
                        .min(evaluated_ns.saturating_add(proof.horizon_ns));
                    if end<=now_ns {return Err("maker no longer has time to withdraw".into());}
                    Some(end)
                } else {None};
                self.prepare(&record.plan, now_ns, deadline, CommandOrigin::Economic, Some(record.sequence))?;
                // An economic certificate above requires a working cut.
                self.refresh_execution(false)?;
                let commands = record.plan.commands.as_slice();
                // Each cut recognizes only the opposite command's exact
                // acknowledgement; its own pending generation stays bound.
                let paired = commands.len() == 2 && commands.iter().all(|c|
                    self.commands.get(&c.id).is_some_and(|i| i.status == CommandStatus::Prepared));
                for (index, command) in commands.iter().enumerate() {
                    let filled = match &command.action {
                        Action::Cancel { key } => Some(self.orders.get(&key.id)
                            .ok_or("economic cancel target missing")?.order.filled),
                        _ => None,
                    };
                    let peer = paired.then(|| commands[1 - index].id);
                    let cut = self.prepared_working_cut(command.id, peer)?;
                    let intent = self.commands.get_mut(&command.id).ok_or("missing decided intent")?;
                    intent.economic_cancel_filled = filled;
                    if matches!(command.action,Action::Post{..}|Action::Amend{..}) {
                        intent.expires_ns=intent.expires_ns.min(maker_deadline.ok_or("missing maker expiry")?);
                    } else {
                        intent.expires_ns=intent.expires_ns.min(deadline);
                    }
                    intent.decision_certificate = Some(certificate.clone());
                    intent.prepared_working_cut = Some(cut);
                }
                self.protective_cancel_ttl_ns = None;
                self.protection_reason = None;
            }
            None => {
                if !record.plan.commands.is_empty() || record.decision.intent_plan().is_ok_and(|p| !p.commands.is_empty()) {
                    return Err("a plan without a certificate cannot be prepared".into());
                }
                // Keep or Unknown: resting orders stay
                // while the independent risk check admits their reachable
                // exposure; otherwise protection withdraws them (§14.3).
                let failure = if self.active_order_ids().is_empty() {
                    None
                } else {
                    self.check_risk(now_ns).err()
                };
                self.protective_cancel_ttl_ns = failure.as_ref().map(|_| self.feedback_cancel_ttl_ns);
                self.protection_reason = failure;
            }
        }
        if matches!(record.decision.choice, Choice::Quote { .. })
            && let Some(t)=record.decision.target.as_deref()
        {
            use crate::control::quote::{Eligibility,Side};
            let cancel=t.fair.timing.iter().find(|t| t.operation==1).ok_or("missing withdrawal evidence")?;
            let deadline=super::maker_cutoff(record.review_ns,economic_until,cancel.last_ns);
            let current_forecast = now_ns < evaluated_ns.saturating_add(t.fair.horizon_ns);
            if current_forecast {
                self.realized.diagnostic_clock = Some((evaluated_ns, now_ns, t.fair.horizon_ns));
            }
            // The withdrawal deadline limits writes and lease extension.
            // It cannot erase the remaining forecast on an order still
            // confirmed resting while protection arranges withdrawal.
            if current_forecast && point_identified && !t.fair.partial_depth
                && let (Ok(basis),Ok(response),Some(ms),Ok(view))=(model.market_basis_sha256(),
                    model.public_response.as_deref(),self.execution.depth_ms,self.public_mid(now_ns)) {
                let live=self.live_quality_keys();
                self.realized.feedback.advance(Some(&basis),now_ns,Some(view),live);
                let budget = self.calibration_index_budget_bytes() as usize;
                self.realized.feedback.observe_decision(&record.decision,record.sequence,now_ns,ms,
                    view.1,response.forgetting_per_second,budget,live);
            }
            for s in 0..2 {
                if deadline>now_ns && current_forecast && t.deferred[s].is_none() && (matches!(t.sides[s], Side::Quote{..})
                    || matches!(t.eligibility[s], Eligibility::RetainPriority)) {
                    self.maker_valid_until_ns[s]=Some(deadline);
                }
            }
        }
        self.last_decision = Some(Arc::clone(record));
        Ok(())
    }
}
