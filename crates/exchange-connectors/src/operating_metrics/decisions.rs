use super::*;

impl OperatingMetrics {
    /// A decision note of this turn, after an `observe` of the state it was
    /// applied to: the decision latency of a record, the search coverage,
    /// the refill's valuation and what an empty side is attributed to until
    /// the orders, the commands or the gates change.
    pub fn note_decision(&mut self, note: &DecisionNote, latency: &mut Latency) {
        self.each(|totals| {
            totals.proposals_ready += u64::from(note.cut_to_proposal_ns.is_some());
            if note.applied_at_ns.is_some() && !note.superseded && let Some(record) = &note.record {
                totals.decisions_applied += 1;
                totals.committed_commands += record.plan.commands.len() as u64;
                totals.post_prepared += record.plan.commands.iter()
                    .filter(|c| matches!(&c.action, Action::Post { .. })).count() as u64;
            }
        });
        if note.elapsed_ns > 0 {
            latency.record(Stage::DecisionCompute, note.elapsed_ns);
        }
        if let Some(elapsed_ns) = note.cut_to_proposal_ns {
            latency.record(Stage::DecisionCutToProposal, elapsed_ns);
        }
        if note.blocked {
            self.each(|totals| totals.decisions_blocked += 1);
            return;
        }
        if note.superseded {
            // The current cut is still to be valued.
            self.each(|totals| totals.decisions_superseded += 1);
            return;
        }
        let Some(record) = &note.record else {
            self.each(|totals| totals.decisions_refused += 1);
            let cause = note.refusal.as_deref().map_or(Gap::DecisionUnknown, unknown_gap);
            let reason = match note.refusal.as_deref() {
                Some("deferred quote target changed") => "target_changed",
                Some("economic decision exceeds its review deadline") => "review_elapsed",
                Some("maker no longer has time to withdraw") => "withdrawal_deadline",
                Some("economic plan does not match the committed desired state") => "plan_changed",
                Some("unidentified external ticker price") => "external_price",
                Some(reason) if reason.contains("outside passive support") => "passive_support",
                _ => GAP_NAMES[cause as usize],
            };
            *self.window.refused_decision_counts.entry(reason).or_default() += 1;
            self.valuation = Some(Valuation { review_ns: note.now_ns, causes: [bit(cause); 2] });
            return;
        };
        if !matches!(record.decision.choice, Choice::Unknown(_)) {
            if let Some(ns) = note.cut_to_diff_ns {
                latency.record(Stage::DecisionCutToDiff, ns);
                self.each(|totals| totals.cut_to_diff_samples += 1);
            } else {
                self.each(|totals| totals.cut_to_diff_missing += 1);
            }
        }
        // The inputs this record valued. Evaluated at its application, with
        // an economic observation, it valued the state then: the open
        // episode, whose changes all came before, ends revalued. A deferred
        // record ends only an episode waiting for exactly its cut.
        let valued = Valued {
            inputs: (
                record.execution_signature.clone(),
                record.economic_observation.clone(),
            ),
            current: record.decision.now_ns == note.now_ns,
        };
        if let Some((since, waiting)) = &self.change
            && (valued.current || *waiting == valued.inputs)
        {
            latency.record(Stage::ChangeToRevaluation, note.now_ns.saturating_sub(*since));
            self.change = None;
            self.revalued_in_turn = true;
            self.each(|totals| totals.revaluations += 1);
        }
        self.valued = Some(valued);
        latency.record(Stage::DecisionDueToProposal, note.now_ns.saturating_sub(note.due_ns));
        match (note.ingress_receive_ns, note.applied_at_ns) {
            (None, _) => self.each(|totals| totals.decisions_without_ingress += 1),
            (Some(_), None) => self.each(|totals| totals.decisions_missing_apply_clock += 1),
            (Some(received), Some(applied)) => match applied.checked_sub(received) {
                Some(elapsed) => { latency.record(Stage::IngressToAppliedDecision, elapsed); }
                None => self.each(|totals| totals.decisions_inverted_ingress_clock += 1),
            },
        }
        // The engine applied this record: it binds the orders as they are,
        // so it is the valuation after any order that ended before it.
        self.each(|totals| {
            totals.decisions += 1;
            match record.decision.choice {
                Choice::Quote { .. } if record.plan.commands.is_empty() => {
                    use mm_core::control::quote::Eligibility::{Pending, RetainPriority};
                    totals.quote_empty_plan += 1;
                    let target = record.decision.target.as_ref();
                    if target.is_some_and(|t| t.eligibility.contains(&RetainPriority)) {
                        totals.quote_empty_keep += 1;
                    } else if target.is_some_and(|t| t.eligibility.contains(&Pending)) {
                        totals.quote_empty_pending += 1;
                    } else {
                        totals.quote_empty_no_target += 1;
                    }
                }
                Choice::Quote { .. } => {},
                Choice::Cancel { .. } => totals.decisions_protective_cancel += 1,
                Choice::Unknown(_) => totals.decisions_unknown += 1,
            }
        });
        // Keep the decision refusal distinct from elapsed depth outage time.
        if let Choice::Unknown(reason)=&record.decision.choice {
            let key=match reason.as_str() {
                r if r.contains("missing market features")=>"market_features",
                r if r.contains("depth behind ticker")=>"depth_behind_ticker",
                r if r.contains("independent price clusters")=>"impact_clusters",
                r if r.contains("no placement timing")=>"post_clock",
                r if r.contains("no cancellation timing")=>"cancel_clock",
                r if r.contains("no execution timing")=>"execution_clock",
                r if r.contains("entry latency exceeds")=>"entry_horizon",
                r if r.contains("no identified forward Fair Value")=>"fair_horizon",
                r if r.contains("Fair Value")=>"fair_calibration",
                other=>GAP_NAMES[unknown_gap(other) as usize],
            };
            *self.window.unknown_decision_counts.entry(key).or_default()+=1;
        }
        self.valuation = match &record.decision.choice {
            Choice::Unknown(reason) => Some(Valuation {
                review_ns: record.review_ns,
                causes: [bit(unknown_gap(reason)); 2],
            }),
            Choice::Quote { .. } => record.decision.target.as_ref().map(|target| {
                use mm_core::control::quote::Eligibility::*;
                // Metrics store Ask first. Target stores Bid first.
                for (counts, i) in self.window.eligibility_counts.iter_mut().zip([1, 0]) {
                    *counts.entry(target.eligibility[i]).or_default() += 1;
                }
                let causes = [1, 0].map(|i| match target.eligibility[i] {
                    _ if target.deferred[i].is_some() => bit(Gap::PendingEntry),
                    Ready | RetainPriority => 0,
                    Pending | CancelBeforeRepost => bit(Gap::PendingEntry),
                    EntryUnavailable | TimingUnavailable | NoResponseEvidence | ServiceUnavailable
                    | ScenarioDisagreement | NoPriceReach | BeforeArrival | NoPenetration
                    | InsideSpread | DisplayUncertain | QueueUnidentified | PeerUnvalued
                    | ValuationFailed | QueueLost => bit(Gap::ConditionMissing),
                    DepthUnavailable | DepthUnaligned | OutsideDepth => bit(Gap::DepthMissing),
                    NonpositiveValue => bit(Gap::NonpositiveValue),
                    RiskLimited => bit(Gap::RiskLimited),
                    BelowMinimum => bit(Gap::BelowMinimum),
                });
                Valuation { review_ns: record.review_ns, causes }
            }),
            Choice::Cancel { .. } => None,
        };
    }

    /// The local times of an order write that just finished.
    pub fn note_send(&mut self, trace: &SendTrace, state: &State, latency: &mut Latency) {
        let intent = state.commands.get(&trace.command_id);
        if self.touch_log.enabled() {
            let receipt = intent.and_then(|i| i.receipt.as_ref());
            self.touch_log.emit(Event::new(Category::Operating, Reason::CommandTiming)
                .command(trace.command_id).state_sequence(state.sequence)
                .diagnostic(serde_json::json!({
                    "stage": "dispatch", "admission":trace.admission, "decision_ingress_ns": trace.decision_ingress_ns,
                    "checked_ns": intent.and_then(|i| i.decision_certificate.as_ref()).map(|c| c.checked_ns),
                    "created_ns": intent.map(|i| i.created_ns), "attempt_ns": trace.attempt_ns,
                    "origin":intent.map(|i|i.origin),
                    "protection_reason":intent.and_then(|i|i.protection_reason.as_deref()),
                    "decision_sequence":intent.and_then(|i|i.decision_sequence),
                    "durable_observed_ns":trace.durable_wait_ns.and_then(|dt|trace.attempt_ns.checked_add(dt)),
                    "permit_sample_ns": trace.permit_sample_ns,
                    "wal_publish_ns": trace.publish_ns,
                    "not_sent": receipt.and_then(|r| r.evidence.strip_prefix("not-sent:"))
                        .map(crate::runlog::redact),
                    "rejection_rule": receipt.and_then(|r| r.rejection_rule.as_deref()),
                    "durable_wait_ns": trace.durable_wait_ns, "send_ns": trace.send_ns,
                    "response_ns": trace.response_ns, "ws": trace.ws,
                    "placed_ms": receipt.and_then(|r| r.placed_ms),
                    "effective_ms": receipt.and_then(|r| r.effective_ms),
                    "confirmed": receipt.map(|r| r.outcome.confirms_command())
                })));
        }
        let operation = intent.map_or(4, |i| {
            mm_core::control::model::CommandOperation::from_action(&i.command.action)
                .map_or(3, |op| op.index())
        });
        // A completed write trace can lack a socket handoff. A response
        // can be a refusal. Only private evidence establishes effect.
        self.each(|totals| {
            totals.attempts_finished[operation] += 1;
            totals.handoffs[operation] += u64::from(trace.send_ns.is_some());
            totals.responses[operation] += u64::from(trace.response_ns.is_some());
        });
        if let Some(intent) = intent {
            latency.record(Stage::DecisionToAttempt, trace.attempt_ns.saturating_sub(intent.created_ns));
        }
        if let Some(wait) = trace.durable_wait_ns {
            latency.record(Stage::AttemptToDurable, wait);
        }
        let Some(send_ns) = trace.send_ns else {
            self.each(|totals| totals.writes_not_sent += 1);
            return;
        };
        latency.record(Stage::AttemptToSend, send_ns.saturating_sub(trace.attempt_ns));
        if let Some(certificate) = intent.and_then(|intent| intent.decision_certificate.as_ref()) {
            if let Some(elapsed) = intent.and_then(|i| send_ns.checked_sub(i.created_ns)) {
                latency.record(Stage::DecisionCommitToSend, elapsed);
            }
            if let Some(elapsed_ns) = send_ns.checked_sub(certificate.checked_ns) {
                latency.record(Stage::DecisionCutToSend, elapsed_ns);
            }
            if let Some(elapsed_ns) = trace.decision_ingress_ns.and_then(|ns| send_ns.checked_sub(ns)) {
                latency.record(Stage::IngressToSend, elapsed_ns);
            } else {
                self.each(|totals| totals.certified_sends_without_ingress += 1);
            }
        }
        match trace.response_ns {
            // The answer's round trip, by protocol: the ordinary command
            // connection (ws-fapi) or a REST write (protection).
            Some(response_ns) => latency.record(
                if trace.ws { Stage::SendToAckWs } else { Stage::SendToAckRest },
                response_ns.saturating_sub(send_ns),
            ),
            None => self.each(|totals| totals.sends_without_response += 1),
        }
        self.each(|totals| totals.sends += 1);
        if let Some(intent) = intent
            && matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
        {
            if crate::model_lifecycle::learner::reserve_observation(
                &mut self.awaiting_effect, state.calibration_index_budget_bytes() as usize,
            ) {
                self.awaiting_effect.push((trace.command_id, send_ns));
            } else {
                // This is only a latency label. Preserve the command and
                // count the missing measurement in its send window.
                self.each(|totals| totals.effects_unproven += 1);
            }
        }
        let Some(Action::Post { key, side, .. }) = intent.map(|intent| &intent.command.action) else {
            return;
        };
        let track = &mut self.sides[usize::from(*side > 0)];
        track.sent = Some((key.id, send_ns));
        track.fill_seen = false;
        if let Some(refill) = &mut track.refill
            && !refill.sent
        {
            // A post of the side after its order ended: the engine admits
            // no second order of a side while one is active.
            refill.sent = true;
            if let Some(dt) = send_ns.checked_sub(refill.since_ns) {
                latency.record(Stage::RefillToSend, dt);
                if refill.after_fill { latency.record(Stage::FillToPost, dt); }
            }
        }
    }
}
