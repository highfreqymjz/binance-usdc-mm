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
            }
        });
        if note.elapsed_ns > 0 {
            latency.record(Stage::DecisionCompute, note.elapsed_ns);
        }
        if let Some(elapsed_ns) = note.cut_to_proposal_ns {
            latency.record(Stage::DecisionCutToProposal, elapsed_ns);
        }
        // A positive B stands until the next note says otherwise; a
        // superseded search leaves the applied one in force.
        if !note.superseded {
            let status = note.record.as_ref().and_then(|record| {
                record.decision.live_status.map(|status| (status, &record.decision.choice))
            });
            self.positive_b = status.is_some_and(|(status, _)| status.positive_economic_advantage);
            self.valued_decision = status.is_some_and(|(status, choice)| {
                status.positive_economic_advantage || matches!(choice, Choice::Baseline)
            });
            self.held.positive_b = self.gates_open && self.positive_b;
            self.held.valued = self.gates_open && self.valued_decision;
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
            self.valuation = Some(Valuation { review_ns: u64::MAX, causes: [bit(Gap::DecisionUnknown); 2] });
            return;
        };
        if !matches!(record.decision.choice, Choice::Unknown(_) | Choice::PendingEntry) {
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
        for track in &mut self.sides {
            if let Some(refill) = &mut track.refill
                && record.decision.live_status.is_some()
                && !matches!(record.decision.choice, Choice::PendingEntry)
                && !refill.valued
            {
                refill.valued = true;
                latency.record(Stage::RefillToValuation, note.now_ns.saturating_sub(refill.since_ns));
            }
        }
        let decision = &record.decision;
        let empty_scan = Default::default();
        let scan = decision.live_scan.as_ref().unwrap_or(&empty_scan);
        let omitted = decision.omitted_count() as u64;
        let sends = matches!(decision.choice, Choice::Candidate(_)) && !record.plan.commands.is_empty();
        // A joint omission can name both sides. Classify it once before
        // accumulating window and run counters; stop codes have no side.
        let need_sides = decision.live_scan.is_some()
            && matches!(decision.choice, Choice::Baseline | Choice::PendingEntry);
        let mut positive_stop = false;
        let mut missing_model = [0u32; 2];
        let mut refused = [0u32; 2];
        for omission in &decision.omissions {
            let (masks, cause) = match omission.code {
                OmissionCode::PositiveBoundReached => {
                    positive_stop = true;
                    if !need_sides { break; }
                    continue;
                }
                OmissionCode::UnvaluedModel => (&mut missing_model, Gap::ConditionMissing),
                OmissionCode::NumericalUnresolved => (&mut refused, Gap::NumericallyUnresolved),
                OmissionCode::CandidateRejected => (&mut refused, Gap::CandidateRefused),
            };
            if need_sides {
                for side in [ASK, BID] {
                    if omission.is_post_side(if side == BID { 1 } else { -1 }) {
                        masks[side] |= bit(cause);
                    }
                }
            }
        }
        let fifo_atoms = scan.evidence.fifo_atoms.iter().copied().fold(0u64, u64::saturating_add);
        let fifo_classes = scan.evidence.fifo_classes.iter().copied().fold(0u64, u64::saturating_add);
        self.each(|totals| {
            totals.decisions += 1;
            if decision.live_scan.is_some() {
                let e = scan.evidence;
                if let Some(clocks) = e.clocks_ns
                    && let Some(previous) = totals.previous_clocks.replace(clocks) {
                    for i in 0..3 { totals.clock_changes[i] += u64::from(previous[i] != clocks[i]); }
                }
                for (total, value) in totals.economic_counts.iter_mut().zip([
                    e.positive_cash, scan.positive_gain,
                    fifo_atoms, fifo_classes,
                ]) { *total = total.saturating_add(value); }
                if scan.positive_gain > 0 {
                    totals.positive_cuts.observe([
                        &record.execution_signature, &record.economic_observation,
                        &decision.model_sha256, &decision.basis_sha256,
                    ], decision.now_ns, e.clocks_ns.and_then(|[l,h,r]| {
                        let span = if e.renewal_paths > 0 { r.checked_mul(2)? } else { r };
                        Some([l,h,span])
                    }));
                }
                totals.pair_funding_refused = totals.pair_funding_refused.saturating_add(e.pair_funding_refused);
                totals.latest_scan = Some(e);
                totals.scan_weighted += u64::from(e.weighted_paths > 0);
                totals.renewal_paths=totals.renewal_paths.saturating_add(e.renewal_paths);
                totals.renewal_query_ns=totals.renewal_query_ns.saturating_add(e.renewal_query_ns);
                totals.interval_views=totals.interval_views.saturating_add(e.interval_views);
                totals.duplicate_origins=totals.duplicate_origins.saturating_add(e.duplicate_origins);
                totals.interval_query_ns=totals.interval_query_ns.saturating_add(e.interval_query_ns);
                let [h, r, l, spread, working] = e.match_excluded;
                let [post, cancel, amend] = e.operation_missing;
                let [pt, ct, at] = e.timing_missing.map(u64::from);
                let [po, co, ao] = e.outcome_missing.map(u64::from);
                let sum = |[a, b]: [u64; 2]| a.saturating_add(b);
                if let Some(count) = totals.depth_scans.get_mut(usize::from(e.depth_class)) {
                    *count = count.saturating_add(1);
                }
                totals.scan_invalid_terminal_price = totals.scan_invalid_terminal_price.saturating_add(e.invalid_terminal_price);
                totals.scan_reverse_queue_missing = totals.scan_reverse_queue_missing.saturating_add(e.reverse_queue_missing);
                let values: [u64; 32] = [
                    matches!(e.depth_class, 2..=4).into(), e.exit_uncovered, e.matched, e.effective_milli,
                    (e.matched > 0).into(), h, r, l, spread, working, post, cancel, amend, pt, ct, at, po, co, ao,
                    e.depth_omitted[0], e.depth_omitted[1], e.joint_prices[0], e.joint_prices[1],
                    e.pair_blocked[0], e.pair_blocked[1], sum(e.single_illegal), sum(e.single_unknown),
                    sum(e.single_nonpositive), sum(e.single_numerical),
                    e.economics.is_some().into(), e.fills_ppm.is_some().into(), e.weighted_paths,
                ];
                for (total, value) in totals.scans.iter_mut().zip(values) {
                    *total = total.saturating_add(value);
                }
                totals.peak_weight_ppm = totals.peak_weight_ppm.max(e.max_weight_ppm);
            }
            match decision.choice {
                Choice::Candidate(_) => totals.decisions_candidate += 1,
                Choice::Baseline => totals.decisions_baseline += 1,
                Choice::PendingEntry => totals.decisions_pending_entry += 1,
                Choice::Unknown(ref reason) => {
                    totals.decisions_unknown += 1;
                    let cause = match reason.as_str() {
                        "Unknown: no latency observations" | "Unknown: no command times"
                        | "Unknown: latency support" | "Unknown: operation has no response clock" =>
                            &mut totals.unknown_command_clock,
                        "Unknown: command rejection share" | "Unknown: amendment termination share" =>
                            &mut totals.unknown_command_outcome,
                        "Unknown: depth behind ticker time" =>
                            &mut totals.unknown_ticker_ahead,
                        "Unknown: execution crosses funding settlement" => &mut totals.unknown_settlement,
                        "Unknown: placement exceeds exchange clock proof" | "Unknown: reference review exceeds exchange clock proof" => &mut totals.unknown_clock_proof,
                        "Unknown: path sample immature" => &mut totals.unknown_immature,
                        "Unknown: existing FIFO lacks aligned level" => &mut totals.unknown_fifo_level,
                        "Unknown: insufficient starting liquidation depth" => &mut totals.unknown_starting_depth,
                        "Unknown: unresolved delivery or position" => &mut totals.unknown_delivery,
                        "Unknown: path horizon mismatch" => &mut totals.unknown_horizon,
                        "Unknown: path spread mismatch" => &mut totals.unknown_spread,
                        "Unknown: surface lacks active depth cut" => &mut totals.unknown_surface_cut,
                        "Unknown: native touch predates private transition" => &mut totals.unknown_pre_transition_touch,
                        r if r.starts_with("Unknown: path ") => &mut totals.unknown_path,
                        r if r.starts_with("Unknown: depth ") || r.starts_with("Unknown: surface ") =>
                            &mut totals.unknown_depth_other,
                        CONDITIONAL_DEADLINE => &mut totals.unknown_conditional_deadline,
                        QUEUE_BUDGET => &mut totals.unknown_queue_budget,
                        r if r.starts_with(SOLVER_BUDGET) => &mut totals.unknown_solver_budget,
                        "Unknown: entry queue coverage" => &mut totals.unknown_entry_queue,
                        r if r.starts_with("Unknown: deferred decision superseded:") || r == "Unknown: decision cut expired before application" => &mut totals.unknown_stale_cut,
                        _ => &mut totals.unknown_other,
                    };
                    *cause += 1;
                }
            }
            totals.decisions_uncovered += u64::from(scan.prices_uncovered > 0);
            totals.decision_peak_reserved_bytes = totals.decision_peak_reserved_bytes.max(scan.peak_reserved_bytes);
            totals.local_reads += u64::from(scan.local_rows > 0);
            totals.local_rows = totals.local_rows.saturating_add(scan.local_rows as u64);
            match decision.live_status {
                Some(status) => {
                    totals.decisions_positive_b += u64::from(status.positive_economic_advantage);
                    // `ranking_unproven` already holds with any omission.
                    totals.decisions_positive_b_proven +=
                        u64::from(status.positive_economic_advantage && !status.ranking_unproven);
                    totals.decisions_ranking_unproven += u64::from(status.ranking_unproven);
                    totals.decisions_search_incomplete += u64::from(status.search_incomplete);
                    totals.decisions_model_unidentified += u64::from(status.model_unidentified);
                    totals.decisions_numerically_unresolved += u64::from(status.numerical_unresolved);
                    totals.decisions_no_positive_edge += u64::from(status.no_positive_edge);
                }
                None => totals.decisions_without_live_status += 1,
            }
            totals.scan_prices_valued += u64::from(scan.prices_valued);
            totals.scan_prices_uncovered += u64::from(scan.prices_uncovered);
            totals.scan_quantities_valued = totals.scan_quantities_valued.saturating_add(scan.quantities_valued);
            totals.scan_no_service = totals.scan_no_service.saturating_add(scan.no_service);
            totals.scan_pair_quantities_domain = totals.scan_pair_quantities_domain.saturating_add(scan.pair_quantities_domain);
            totals.scan_pair_quantities_valued = totals.scan_pair_quantities_valued.saturating_add(scan.pair_quantities_valued);
            totals.scan_pair_nonpositive_leg = totals.scan_pair_nonpositive_leg.saturating_add(scan.pair_nonpositive_leg);
            totals.scan_pair_positive_mixed = totals.scan_pair_positive_mixed.saturating_add(scan.pair_positive_mixed);
            totals.scan_pair_crossed = totals.scan_pair_crossed.saturating_add(scan.pair_crossed);
            totals.scan_terminal_unavailable = totals.scan_terminal_unavailable.saturating_add(scan.terminal_unavailable);
            totals.scan_score_unavailable = totals.scan_score_unavailable.saturating_add(scan.score_unavailable);
            totals.scan_legal_refused = totals.scan_legal_refused.saturating_add(scan.legal_refused);
            let source = &scan.evidence.all_priced;
            let target = &mut totals.all_priced;
            target.rows = target.rows.saturating_add(source.rows);
            target.pairs = target.pairs.saturating_add(source.pairs);
            target.incomplete_service = target.incomplete_service.saturating_add(source.incomplete_service);
            target.positive_hold = target.positive_hold.saturating_add(source.positive_hold);
            target.positive_marked = target.positive_marked.saturating_add(source.positive_marked);
            target.positive_final = target.positive_final.saturating_add(source.positive_final);
            target.lost_to_terminal = target.lost_to_terminal.saturating_add(source.lost_to_terminal);
            target.lost_to_dispatch = target.lost_to_dispatch.saturating_add(source.lost_to_dispatch);
            for i in 0..target.sums_pico.len() {
                target.sums_pico[i] = target.sums_pico[i].saturating_add(source.sums_pico[i]);
                target.missing[i] = target.missing[i].saturating_add(source.missing[i]);
            }
            totals.scan_positive_gain = totals.scan_positive_gain.saturating_add(scan.positive_gain);
            totals.scan_mandate_refused = totals.scan_mandate_refused.saturating_add(scan.mandate_refused);
            totals.scan_unsafe_pair = totals.scan_unsafe_pair.saturating_add(scan.unsafe_pair);
            totals.scan_nonpositive_gain = totals.scan_nonpositive_gain.saturating_add(scan.nonpositive_gain);
            totals.scan_numerical_gain = totals.scan_numerical_gain.saturating_add(scan.numerical_gain);
            totals.scan_plans_domain = totals.scan_plans_domain.saturating_add(scan.plans_domain);
            totals.scan_plans_visited = totals.scan_plans_visited.saturating_add(scan.plans_visited);
            totals.scan_plans_refused = totals.scan_plans_refused.saturating_add(scan.plans_refused);
            totals.scan_plans_quota_refused = totals.scan_plans_quota_refused.saturating_add(scan.plans_quota_refused);
            totals.scan_positive_ended += u64::from(positive_stop);
            totals.scan_elapsed_ns = totals.scan_elapsed_ns.saturating_add(scan.elapsed_ns);
            totals.omissions = totals.omissions.saturating_add(omitted);
            for side in [ASK, BID] {
                let post = &scan.posts[side];
                let counts = [post.prices, post.valued, post.no_legal_quantity, post.uncovered];
                for (total, count) in totals.sides[side].posts.iter_mut().zip(counts) {
                    *total += u64::from(count);
                }
            }
        });
        if sends {
            // Its command changes the orders: the next decision reads them.
            self.valuation = None;
            return;
        }
        let mut causes = [0u32; 2];
        for side in [ASK, BID] {
            causes[side] = match (&decision.choice, &decision.live_scan) {
                (Choice::Unknown(reason), _) => bit(unknown_gap(reason)),
                (Choice::Baseline, None) => bit(Gap::DecisionUnknown),
                (Choice::PendingEntry, None) => bit(Gap::PendingEntry),
                (Choice::Candidate(_), _) => bit(Gap::CandidateRefused),
                (Choice::Baseline | Choice::PendingEntry, Some(scan)) => {
                    let post = &scan.posts[side];
                    let mut mask = scan_gap_mask(scan, side, matches!(decision.choice, Choice::PendingEntry));
                    let model = missing_model[side];
                    mask |= refused[side];
                    if post.no_legal_quantity > 0 && post.valued == 0 {
                        mask |= bit(Gap::NoLegalQuantity);
                    }
                    // A valued post of this side whose sign the error
                    // leaves open (§6 数值未分辨).
                    let unresolved = if decision.live_status
                        .is_some_and(|status| status.numerical_unresolved_posts[side])
                    {
                        bit(Gap::NumericallyUnresolved)
                    } else {
                        0
                    };
                    if mask != 0 {
                        mask | model | unresolved
                    } else if post.valued > 0 {
                        // The side had valued candidates and none with a
                        // positive B: unresolved first when one of them had
                        // an open sign. The decision's unidentified models
                        // are not said of either side.
                        unresolved | bit(Gap::EvaluatedNoAction) | model
                    } else if (model | unresolved) != 0 {
                        model | unresolved
                    } else {
                        // Omissions beyond the retained ones name no side.
                        bit(Gap::NoCandidate)
                    }
                }
            };
        }
        self.valuation = Some(Valuation { review_ns: record.review_ns, causes });
    }

    /// The local times of an order write that just finished.
    pub fn note_send(&mut self, trace: &SendTrace, state: &State, latency: &mut Latency) {
        let intent = state.commands.get(&trace.command_id);
        if self.touch_log.enabled() {
            let receipt = intent.and_then(|i| i.receipt.as_ref());
            self.touch_log.emit(Event::new(Category::Operating, Reason::CommandTiming)
                .command(trace.command_id).state_sequence(state.sequence)
                .diagnostic(serde_json::json!({
                    "stage": "dispatch", "decision_ingress_ns": trace.decision_ingress_ns,
                    "checked_ns": intent.and_then(|i| i.decision_certificate.as_ref()).map(|c| c.checked_ns),
                    "created_ns": intent.map(|i| i.created_ns), "attempt_ns": trace.attempt_ns,
                    "origin":intent.map(|i|i.origin),
                    "protection_reason":intent.and_then(|i|i.protection_reason.as_deref()),
                    "decision_sequence":intent.and_then(|i|i.decision_sequence),
                    "durable_observed_ns":trace.durable_wait_ns.and_then(|dt|trace.attempt_ns.checked_add(dt)),
                    "permit_sample_ns": trace.permit_sample_ns,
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
