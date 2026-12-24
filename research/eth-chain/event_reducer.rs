use super::*;

// A native full fill above the requested reduced total rules out the
// amendment as the final terms. Equal totals leave no residual even after repricing.
fn exhausted_terms(order: &Order, original: Option<i64>, amended: Option<i64>,
    total: Option<i64>, fact: &crate::recovery::OrderFact) -> bool {
    fact.terminal && fact.total > 0 && fact.filled == fact.total
        && order.terminal && order.total == fact.total && order.filled == fact.total
        && original == Some(fact.price_atoms) && fact.price_atoms > 0
        && amended.is_some_and(|p| p > 0)
        && matches!(order.pending, Pending::UnknownAmend { new_total }
            if total == Some(new_total) && new_total > 0
            && new_total <= fact.filled)
}

#[test]
fn unchanged_amend_requires_both_generations_exhausted() -> Result<()> {
    let mut order = Order::new(1, 36)?;
    order.reconcile(36, 0, false)?;
    order.begin(Pending::Amend { new_total: 36 })?;
    order.timeout();
    let mut fact = crate::recovery::OrderFact {
        id: 1, generation: 0, side: 1, price_atoms: 6043, total: 36,
        filled: 36, terminal: true, terminal_observed_by_ms: Some(123),
    };
    let check = |o: &Order, f: &crate::recovery::OrderFact| exhausted_terms(o, Some(6043), Some(6043), Some(36), f);
    order.fill(1, 35)?;
    order.close_if_filled();
    assert!(!check(&order, &fact));
    order.fill(2, 1)?;
    order.close_if_filled();
    assert!(check(&order, &fact));
    assert!(exhausted_terms(&order, Some(6043), Some(6044), Some(36), &fact));
    assert!(exhausted_terms(&order, Some(6043), Some(6042), Some(36), &fact));
    assert_eq!(reserved_amend_price(5990, 5989), 5990);
    assert_eq!(reserved_amend_price(5994, 5995), 5995);
    assert!(!exhausted_terms(&order, Some(6044), Some(6043), Some(36), &fact));
    assert!(!exhausted_terms(&order, Some(6043), None, Some(36), &fact));
    assert!(!exhausted_terms(&order, Some(6043), Some(6043), Some(37), &fact));
    fact.terminal = false;
    assert!(!check(&order, &fact));
    Ok(())
}

#[test]
fn original_full_fill_excludes_smaller_amendment() -> Result<()> {
    let mut order = Order::new(-1, 75)?;
    order.reconcile(75, 0, false)?;
    order.begin(Pending::Amend { new_total: 12 })?;
    order.timeout();
    order.fill(1, 75)?;
    order.close_if_filled();
    let mut fact = crate::recovery::OrderFact {
        id: 1, generation: 26, side: -1, price_atoms: 5961, total: 75,
        filled: 75, terminal: true, terminal_observed_by_ms: Some(123),
    };
    let check = |f: &crate::recovery::OrderFact, n| exhausted_terms(&order, Some(5961), Some(5963), Some(n), f);
    assert!(check(&fact, 12));
    assert!(!check(&fact, 11));
    fact.price_atoms = 5963;
    assert!(!check(&fact, 12));
    fact.price_atoms = 5961;
    fact.filled = 74;
    assert!(!check(&fact, 12));
    Ok(())
}

impl State {
    // A native full fill proves no remaining exposure. Stage retirement
    // on a private state until the complete account reconciles, never
    // manufacture a write receipt, generation change or rejection.
    fn reconcile_terminal(&mut self, snapshot: &crate::recovery::Snapshot) -> Result<crate::recovery::Report> {
        let mut staged = None;
        for fact in &snapshot.orders {
            let Some((id, serial, requested)) = self.exhausted_command(snapshot, fact)? else { continue };
            let next = staged.get_or_insert_with(|| self.clone());
            next.requests.budget.resolve(&format!("core/{id}"), serial)?;
            let managed = next.orders.get_mut(&fact.id).ok_or("missing exhausted order")?;
            let proof = match managed.order.pending {
                Pending::UnknownAmend { new_total } if new_total < fact.total =>
                    format!("exhausted-before-shrink:{new_total}:{}", snapshot.evidence_hash),
                Pending::UnknownAmend { .. } if requested != fact.price_atoms =>
                    format!("exhausted-before-reprice:{requested}:{}", snapshot.evidence_hash),
                _ => format!("exhausted:{}", snapshot.evidence_hash),
            };
            managed.order.pending = Pending::None;
            // Preparation reserved the higher of both prices. Restore the proven
            // native terminal price only on the staged reconciliation copy.
            managed.price = fact.price_atoms;
            next.refresh_order_indexes(fact.id);
            let intent = next.commands.get_mut(&id).ok_or("missing exhausted command")?;
            intent.status = CommandStatus::TerminalUnknown;
            intent.resolved_evidence = Some(proof);
            next.remove_pending_command(id);
        }
        if let Some(mut next) = staged {
            let report = crate::recovery::reconcile(&next, snapshot)?;
            if report.issues.is_empty() {
                next.archive_recovered_terminal_reports()?;
                *self = next;
                return Ok(report);
            }
        }
        crate::recovery::reconcile(self, snapshot)
    }

    fn exhausted_command(&self, snapshot: &crate::recovery::Snapshot,
        fact: &crate::recovery::OrderFact) -> Result<Option<(u64, u64, i64)>> {
        if !fact.terminal || fact.filled != fact.total || fact.total <= 0 { return Ok(None); }
        let mut pending = self.pending_commands_for_order(fact.id);
        let Some((id, intent)) = pending.next() else { return Ok(None) };
        let Some(managed) = self.orders.get(&fact.id) else { return Ok(None) };
        let (key, requested) = match intent.command.action {
            Action::Amend { key, new_generation, price, total_lots } => {
                if new_generation <= key.generation || managed.reduce_only { return Ok(None); }
                let terms = if intent.rule_version == self.config.contract.identity.rules_version {
                    let units = self.config.contract.units();
                    (price.checked_mul(units.tick), total_lots.checked_mul(units.lot))
                } else {
                    // A rule update may change tick or lot. Only an accepted
                    // predecessor under the same historical rules can prove
                    // that both commands requested identical native terms.
                    let identical = self.order_generation_commands(fact.id).any(|prior| {
                        prior.rule_version == intent.rule_version
                            && prior.status == CommandStatus::Confirmed
                            && prior.receipt.as_ref().is_some_and(|r|
                                r.outcome == ReceiptOutcome::Accepted && r.total == fact.total)
                            && match prior.command.action {
                                Action::Post { key: original, price: p, lots, .. } =>
                                    original == key && p == price && lots == total_lots,
                                Action::Amend { new_generation: generation, price: p, total_lots: lots, .. } =>
                                    generation == key.generation && p == price && lots == total_lots,
                                _ => false,
                            }
                    });
                    if !identical { return Ok(None); }
                    (intent.previous_price, Some(managed.order.total))
                };
                let Some(requested) = terms.0 else { return Ok(None) };
                if managed.price != reserved_amend_price(fact.price_atoms, requested)
                    || managed.order.side != fact.side { return Ok(None); }
                if !exhausted_terms(&managed.order, intent.previous_price, terms.0, terms.1, fact) {
                    return Ok(None);
                }
                (key, requested)
            }
            // A fully executed resting order cannot be cancelled again.
            // Its terminal is evidence of exhaustion, not a successful cancel.
            Action::Cancel { key } if intent.recoverable_cancel()
                && managed.order.pending == Pending::UnknownCancel
                && managed.order.terminal && managed.order.total == fact.total
                && managed.order.filled == fact.total && managed.price == fact.price_atoms
                && !managed.reduce_only => (key, fact.price_atoms),
            _ => return Ok(None),
        };
        let Some(request) = self.requests.budget.reservations.get(&format!("core/{id}")) else { return Ok(None) };
        let Some(update) = fact.terminal_observed_by_ms else { return Ok(None) };
        // Sent is a local handoff stamp and may not survive the crash.
        // The durable Attempt and its charged interval must still precede
        // the complete recovery cut. Never infer a socket write from them.
        let Some(attempt) = intent.attempted_ns else { return Ok(None) };
        let covers = |[start,end]: [u64;2]| start <= update && update < end
            && start <= request.interval.lower_ms && request.interval.upper_ms < end;
        if pending.next().is_some() || intent.status != CommandStatus::Unknown
            || intent.command.id != id || intent.resolved_evidence.is_some()
            || intent.receipt.is_some() || intent.request_serial != Some(request.serial)
            || request.state != crate::request_budget::AttemptState::Unknown
            || request.purpose != intent.cost_kind().1
            || attempt < intent.created_ns || attempt > snapshot.started_ns
            || intent.sent_ns.is_some_and(|sent| sent < attempt || sent > snapshot.started_ns)
            || key.id != fact.id || key.generation != fact.generation
            || self.terminal_reports.get(&fact.id).is_some_and(|report|
                report.order != key || report.total != fact.total || report.filled != fact.filled
                    || report.receipt.is_some())
            || !snapshot.fill_history_ms.is_some_and(covers)
            || !snapshot.cash_history.as_ref().is_some_and(|h| covers(h.bounds_ms))
        { return Ok(None); }
        let mut sum = 0i64;
        let mut seen = BTreeSet::new();
        for (trade_id, qty) in managed.order.trades() {
            let Some(t) = self.ledger.lookup_trade(trade_id)? else { return Ok(None) };
            if t.managed_order_id != Some(fact.id) || t.quantity != qty || t.side != fact.side
                || t.execution_ms.is_none_or(|ms| ms == 0 || ms > update)
                || t.fee.is_none() || !t.native_trade_id.is_some_and(|n| seen.insert(n))
            { return Ok(None); }
            sum = sum.checked_add(qty).ok_or("execution sum overflow")?;
        }
        Ok((sum == fact.total).then_some((id, request.serial, requested)))
    }

    /// Roll back only unattempted work. A prepared amendment owns both
    /// the pending quantity and its previous price. Restore both before
    /// refreshing the public display and retiring the peer link.
    fn abandon_unsent(&mut self, id: u64, reason: Option<String>, missing_order: &'static str) -> Result<()> {
        // Only a still-bound pair may shed a local leg. Never rebase a
        // changed account, execution generation or model on withdrawal.
        let survivor = self.independent_peer(id);
        let intent = self.commands.get_mut(&id).ok_or("missing unsent command")?;
        let target = match intent.status {
            CommandStatus::Waiting => None,
            CommandStatus::Prepared => {
                let target = Self::command_order_id(&intent.command);
                let order = self.orders.get_mut(&target).ok_or(missing_order)?;
                order.order.reject_command()?;
                if let Some(price) = intent.previous_price {
                    order.price = price;
                }
                Some(target)
            }
            _ => return Err("only an unsent command can be withdrawn".into()),
        };
        intent.status = CommandStatus::Abandoned;
        if reason.is_some() { intent.resolved_evidence = reason; }
        if let Some(target) = target { self.refresh_order_indexes(target); }
        self.remove_pending_command(id);
        if let Some(peer) = survivor {
            self.refresh_execution(false)?;
            let cut = self.prepared_working_cut(peer, None)?;
            self.commands.get_mut(&peer).ok_or("missing surviving command")?
                .prepared_working_cut = Some(cut);
        }
        Ok(())
    }

    pub(super) fn apply_scoped(&mut self, event: &Event, joint_frame: bool) -> Result<()> {
        self.reduce_event(event, joint_frame, &mut None)
    }

    pub(super) fn reduce_event(&mut self, event: &Event, joint_frame: bool, withdraw: &mut Option<u64>) -> Result<()> {
        self.invalidate_decision_inputs();
        if !matches!(event, Event::BeginSession | Event::AuthorizeHandback { .. }) {
            self.service_stop = None;
        }
        match event {
            Event::StreamRoundTrip { ns, .. } => {
                if *ns == 0 { return Err("zero stream round trip".into()); }
            }
            Event::RequestExclusiveWindows {
                time,
                exclusive_since_ms,
                proof_hash,
            } => {
                if self.adapter_binding.is_none()
                    || proof_hash.len() != 64
                    || !proof_hash.bytes().all(|c| c.is_ascii_hexdigit())
                {
                    return Err("exclusive baseline lacks adapter/ownership proof".into());
                }
                self.requests
                    .budget
                    .open_exclusive_windows(*time, *exclusive_since_ms)?;
            }
            Event::RetireRequests { time } => {
                let abandoned_prepared = self.commands.values()
                    .filter(|intent| intent.status == CommandStatus::Abandoned && intent.attempted_ns.is_none())
                    .filter_map(|intent| intent.request_serial.map(|_| format!("core/{}", intent.command.id)))
                    .collect::<Vec<_>>();
                self.requests.budget.abandon_prepared_commands(&abandoned_prepared)?;
                self.requests.budget.retire_expired_requests(*time)?;
                let reservations = &self.requests.budget.reservations;
                self.services = self.services.iter()
                    .filter(|(id, _)| reservations.contains_key(&format!("service/{id}")))
                    .map(|(id, record)| (*id, record.clone()))
                    .collect();
            }
            Event::ServiceAttempt(attempt) => {
                if attempt.id <= self.last_service_id {
                    return Err("reused service generation".into());
                }
                self.clock(attempt.now_ns)?;
                self.last_service_id = attempt.id;
                let generation = if attempt.kind == crate::service::Kind::Deadman {
                    self.apply_inner(&Event::DeadmanRequested {
                        now_ns: attempt.now_ns,
                    })?;
                    Some(self.safety.renewal_generation)
                } else {
                    None
                };
                crate::service::begin(&mut self.services, &mut self.requests, attempt, generation)?;
            }
            Event::ServiceRenewed {
                id,
                now_ns,
                countdown_ms,
                evidence_hash,
            } => {
                let generation = self
                    .services
                    .get(id)
                    .and_then(|r| r.deadman_generation)
                    .ok_or("missing renewal attempt")?;
                self.apply_inner(&Event::DeadmanConfirmed {
                    now_ns: *now_ns,
                    generation,
                    countdown_ms: *countdown_ms,
                })?;
                crate::service::finish(
                    &mut self.services,
                    &mut self.requests,
                    *id,
                    Some(evidence_hash),
                )?;
            }
            Event::VenueCancelled {
                id,
                algo,
                now_ns,
                evidence_hash,
            } => {
                if !sweeps(&self.halted) {
                    return Err("venue cancel-all outside a stop or takeover".into());
                }
                let expected = if *algo {
                    crate::service::Kind::CancelAllAlgoOrders
                } else {
                    crate::service::Kind::CancelAllOrders
                };
                if !self.services.get(id).is_some_and(|service|
                    service.attempt.kind == expected && service.attempt.now_ns <= *now_ns)
                {
                    return Err("venue cancellation does not match its attempt or clock".into());
                }
                if *algo {
                    self.venue_sweep.algo_ns = Some(*now_ns);
                } else {
                    self.venue_sweep.ordinary_ns = Some(*now_ns);
                }
                crate::service::finish(
                    &mut self.services,
                    &mut self.requests,
                    *id,
                    Some(evidence_hash),
                )?;
            }
            Event::AlgoOrdersObserved {
                open,
                now_ns,
                evidence_hash,
            } => {
                if evidence_hash.len() != 64 {
                    return Err("conditional order snapshot without evidence".into());
                }
                self.venue_sweep.open_algo_orders = Some(*open);
                self.venue_sweep.algo_checked_ns = Some(*now_ns);
                if *open > 0 {
                    self.halted.insert(CONDITIONAL_ORDERS_HALT.into());
                } else {
                    self.halted.remove(CONDITIONAL_ORDERS_HALT);
                }
            }
            Event::ServiceResponse { id, raw } => {
                // Retiring a request revokes its authority, not its historical
                // identity. A late response still belongs in the durable WAL;
                // ServiceResult and authority grants separately require a live
                // reservation. Future/unadmitted identifiers remain invalid.
                if *id == 0 || *id > self.last_service_id || raw.is_empty() {
                    return Err("unsolicited service response".into());
                }
            }
            Event::WsAccountAnswered { id, evidence_hash, sent_ns, receive_ns, timeout_ns } => {
                let attempt = &self.services.get(id).ok_or("unknown WS account read")?.attempt;
                if attempt.kind != crate::service::Kind::WsAccountRead
                    || *sent_ns < attempt.now_ns || receive_ns <= sent_ns
                    || receive_ns.checked_sub(attempt.now_ns).is_none_or(|elapsed| elapsed >= *timeout_ns)
                {
                    return Err("invalid WS account response clock".into());
                }
                crate::service::finish(&mut self.services, &mut self.requests, *id, Some(evidence_hash.as_str()))?;
            }
            Event::ServiceResult { id, evidence_hash } => {
                crate::service::finish(
                    &mut self.services,
                    &mut self.requests,
                    *id,
                    evidence_hash.as_deref(),
                )?;
            }
            Event::BindAdapter { fingerprint } => {
                if fingerprint.len() != 64
                    || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
                    || self
                        .adapter_binding
                        .as_ref()
                        .is_some_and(|old| old != fingerprint)
                    || (self.adapter_binding.is_none()
                        && self.commands.values().any(|i| {
                            matches!(
                                i.status,
                                CommandStatus::Attempted
                                    | CommandStatus::Unknown
                                    | CommandStatus::Confirmed
                                    | CommandStatus::TerminalUnknown
                            )
                        }))
                {
                    return Err("adapter binding mismatch or unsafe state migration".into());
                }
                self.adapter_binding = Some(fingerprint.clone());
            }
            Event::ContractChanged { contract } => {
                contract.validate()?;
                let old = &self.config.contract;
                if contract.identity.rules_version <= old.identity.rules_version
                    || !old.same_accounting_basis(contract)?
                {
                    return Err(
                        "rule change alters accounting identity or does not advance version".into(),
                    );
                }
                let ids: Vec<_> = self
                    .pending_commands()
                    .filter(|(_, i)| {
                        matches!(i.status, CommandStatus::Waiting | CommandStatus::Prepared)
                    })
                    .map(|(id, _)| id)
                    .collect();
                for id in ids {
                    self.abandon_unsent(id, None, "missing stale order")?;
                }
                if self.config.contract.units().tick != contract.units().tick {
                    self.own_displayed.take();
                }
                Arc::make_mut(&mut self.config).contract = (**contract).clone();
                self.contract_identity = OnceLock::new();
                self.invalidate_account_basis();
                self.clear_publication();
                self.model_unavailable = None;
                self.replacement_market = None;
                self.recovery = None;
                self.position_confirmed = false;
                self.halted.insert("reconciliation_required".into());
            }
            Event::RequestPolicyChanged {
                version,
                limits,
                command_costs,
            } => {
                self.requests.reconfigure(*version, limits, command_costs)?;
                self.invalidate_account_basis();
            }
            Event::Reconciliation(snapshot) | Event::ResumeReconciliation(snapshot) => {
                let report = self.reconcile_terminal(snapshot)?;
                self.clock(snapshot.completed_ns)?;
                if report.issues.is_empty() {
                    self.halted.remove("reconciliation_required");
                } else {
                    self.halted.insert("reconciliation_required".into());
                }
                // Fees, cash, order or command differences keep new risk
                // locked but say nothing against the position itself.
                // An unknown or unlisted venue order could match a reduce.
                self.position_confirmed = !report.issues.iter().any(|issue| {
                    matches!(
                        issue.as_str(),
                        "position_difference"
                            | "fills_not_complete"
                            | "invalid_fill_history_range"
                            | "orders_not_complete"
                            | "missing_private_overlap"
                    ) || issue.starts_with("private_overlap:")
                        || issue.starts_with("external_order:")
                }) && snapshot.orders.iter().all(|fact| {
                    // Venue quantity still live on an own order beyond what the
                    // kernel tracks (wrong side, larger, or one it closed)
                    // could cross or self-match a reduce.
                    let live = if fact.terminal {
                        0
                    } else {
                        fact.total - fact.filled
                    };
                    live == 0
                        || self.orders.get(&fact.id).is_some_and(|o| {
                            o.order.side == fact.side && o.order.remaining_bound() >= live
                        })
                });
                if report.issues.is_empty() && self.position_confirmed
                    && !self.halted.contains(REDUCE_REFUSED_HALT)
                    && self.last_reduce_refusal.as_ref().is_some_and(|&(old, at, _)| {
                        old != self.ledger.position && report.started_ns > at
                    })
                {
                    // A newly confirmed position is a different basis for sizing.
                    self.last_reduce_refusal = None;
                }
                if report.issues.is_empty() && self.position_confirmed && self.handback_sequence.take().is_some() {
                    for reason in [WATCHDOG_TAKEOVER_HALT, SHUTDOWN_HALT, "driver_failure"] {
                        self.halted.remove(reason);
                        self.reduce_halts.remove(reason);
                    }
                    if self.halted.is_empty() { self.safety.emergency_reason = None; }
                }
                self.capture_operating_boundary(snapshot, &report, matches!(event, Event::ResumeReconciliation(_)));
                self.recovery = Some(report);
                self.invalidate_account_basis();
                self.activate_ready(snapshot.completed_ns)?;
            }
            Event::ClearTrip {
                reason,
                reconciliation_hash,
            } => {
                let report = self
                    .recovery
                    .as_ref()
                    .ok_or("clear trip requires reconciliation")?;
                if !report.issues.is_empty()
                    || report.snapshot_hash != *reconciliation_hash
                    || report.completed_ns != self.clock_ns
                    || reason == WATCHDOG_TAKEOVER_HALT
                    || reason == "reconciliation_required"
                {
                    return Err("trip clear lacks current complete recovery evidence".into());
                }
                self.halted.remove(reason);
                self.reduce_halts.remove(reason);
                // Clearing this halt on complete reconciliation starts a new
                // reduction proof, independent of the prior refused action.
                if reason == REDUCE_REFUSED_HALT {
                    self.last_reduce_refusal = None;
                }
                if self.halted.is_empty() {
                    self.safety.emergency_reason = None;
                }
            }
            Event::TransportResponse {
                command_id,
                payload,
            } => {
                if payload.is_empty()
                    || self.commands.get(command_id).is_none_or(|intent| {
                        intent.request_serial.is_none()
                            || !matches!(
                                intent.status,
                                CommandStatus::Attempted
                                    | CommandStatus::Unknown
                                    | CommandStatus::Confirmed
                                    | CommandStatus::TerminalUnknown
                                    | CommandStatus::Rejected
                            )
                    })
                {
                    return Err("transport evidence lacks an admitted attempt".into());
                }
                use sha2::{Digest, Sha256};
                let evidence_hash = format!("{:x}", Sha256::digest(payload));
                if self
                    .transport_evidence
                    .get(command_id)
                    .is_some_and(|old| old != &evidence_hash)
                {
                    return Err("conflicting transport evidence".into());
                }
                self.transport_evidence.insert(*command_id, evidence_hash);
            }
            Event::OrderQueryResponse {
                command_id,
                receive_ns,
                payload,
            } => {
                if payload.is_empty()
                    || self.commands.get(command_id).is_none_or(|intent| {
                        !matches!(
                            intent.status,
                            CommandStatus::Attempted
                                | CommandStatus::Unknown
                                | CommandStatus::Confirmed
                                | CommandStatus::TerminalUnknown
                                | CommandStatus::Rejected
                        )
                    })
                {
                    return Err("order query evidence lacks an actual attempted command".into());
                }
                self.clock(self.clock_ns.max(*receive_ns))?;
            }
            Event::ModelFault { reason } => {
                // The fault is the model's: `check_model_available` refuses
                // every economic decision until the epoch is retired and a
                // model is formed again. It is no account or protection
                // fact, so it latches no halt: protection, reductions and
                // the deadman stay on their own evidence.
                self.model_fault = Some(reason.clone());
                self.last_decision = None;
                self.safety.health = None;
            }
            Event::MarketRecovered { now_ns } => {
                self.clock(*now_ns)?;
                let model = self.model.clone().ok_or("market recovery without a model")?;
                if self.model_unavailable.is_none() {
                    return Err("market recovery without an outage".into());
                }
                // A genuine recovery establishes a fresh observation origin.
                self.public_prints.restart(self.sequence.saturating_add(1));
                let mut market = MarketState::new(&model, model.sha256()?, *now_ns)?;
                if let Some(previous) = self.market.as_deref() {
                    market.calibration.carry_measurements(&previous.calibration);
                }
                self.market = Some(Arc::new(market));
                self.model_since_ns = Some(*now_ns);
                self.model_unavailable = None;
            }
            Event::ModelUnavailable { reason, now_ns } => {
                self.clock(*now_ns)?;
                if self.model.is_none() || self.market.is_none() {
                    return Err("model outage without an installed model".into());
                }
                if let Some(market) = &mut self.market {
                    Arc::make_mut(market).degrade(reason.clone());
                }
                let unsent: Vec<_> = self
                    .pending_commands()
                    .filter(|(_, i)| {
                        matches!(i.status, CommandStatus::Waiting | CommandStatus::Prepared)
                            && matches!(
                                i.command.action,
                                Action::Post { .. } | Action::Amend { .. }
                            )
                    })
                    .map(|(id, _)| id)
                    .collect();
                for id in unsent {
                    self.abandon_unsent(id, Some(reason.clone()), "missing unsent order")?;
                }
                self.activate_ready(*now_ns)?;
                self.last_decision = None;
                self.protective_cancel_ttl_ns = Some(self.feedback_cancel_ttl_ns);
                self.protection_reason = Some(format!("model outage: {reason}"));
                self.model_outages = self
                    .model_outages
                    .checked_add(1)
                    .ok_or("model outage counter overflow")?;
                self.model_unavailable = Some(reason.clone());
            }
            Event::EvidenceApplied { frame, applied_ns, .. } => {
                if self.public_duplicate(frame)? {
                    return Ok(());
                }
                if *applied_ns < self.clock_ns || frame.receive_ns > *applied_ns {
                    return Err("invalid evidence apply clock".into());
                }
                // The fact handler validates per-source sequence and individual
                // book/mark/trade clocks; receipt timestamps are never rewritten.
                // This transient clock is local to the atomic apply candidate.
                if self
                    .source_receive_ns
                    .get(&frame.source)
                    .is_some_and(|old| frame.receive_ns < *old)
                {
                    return Err("backward source receive timestamp".into());
                }
                self.clock_ns = frame.receive_ns;
                self.apply_frame(frame, false)?;
                // The market covariates and the public health follow the
                // committed facts at `applied_ns`, once (`apply_committed`).
                self.clock_ns = *applied_ns;
            }
            Event::EvidenceFrame(frame) => {
                frame.validate()?;
                if frame.identity != self.config.contract.identity {
                    return Err("input belongs to another account/product".into());
                }
                if self.public_seen(frame)? {
                    return Ok(());
                }
                self.apply_frame(frame, joint_frame)?;
            }
            Event::ReferencePrice(price) => {
                if !price.valid()
                    || self
                        .reference_price
                        .as_ref()
                        .is_some_and(|old| price.receive_ns < old.receive_ns)
                {
                    return Err("invalid or backward reference price".into());
                }
                self.clock(price.receive_ns)?;
                self.reference_price = Some(price.clone());
            }
            Event::AuthorityUnavailable {
                endpoint,
                reason,
                now_ns,
            } => {
                if !matches!(endpoint.as_str(), "/fapi/v1/exchangeInfo" | "/fapi/v1/time")
                    || reason.is_empty()
                {
                    return Err("invalid missing official source".into());
                }
                self.clock(self.clock_ns.max(*now_ns))?;
                self.authority_sources.remove(endpoint);
                self.authority_faults
                    .insert(endpoint.clone(), reason.clone());
                self.last_decision = None;
            }
            Event::AuthorityObservation(value) => {
                if !matches!(
                    value.endpoint.as_str(),
                    "/fapi/v1/exchangeInfo" | "/fapi/v1/time"
                ) || value.evidence_hash.len() != 64
                    || !value.evidence_hash.bytes().all(|b| b.is_ascii_hexdigit())
                    || value.contract_sha256
                        != self.contract_identity()?
                    || value
                        .valid_until_ns
                        .is_some_and(|until| until <= value.receive_ns)
                    || value
                        .clock_offset_ms
                        .is_some_and(|(lower, upper)| lower > upper)
                    || value.request_started_ns.is_some_and(|start| {
                        value.endpoint != "/fapi/v1/time" || start > value.receive_ns
                    })
                    || value.rate_limits.iter().any(|(key, limit)| {
                        !(key.starts_with("x-mbx-used-weight-")
                            || key.starts_with("x-mbx-order-count-"))
                            || limit.window_ms == 0
                            || limit.capacity == 0
                    })
                    || (value.endpoint != "/fapi/v1/exchangeInfo"
                        && (!value.rate_limits.is_empty() || value.max_open_orders.is_some()))
                    || (value.endpoint == "/fapi/v1/exchangeInfo"
                        && value.max_open_orders.is_none_or(|limit| limit == 0))
                {
                    return Err("invalid official response identity/validity".into());
                }
                if self
                    .authority_sources
                    .get(&value.endpoint)
                    .is_some_and(|old| {
                        value.receive_ns < old.receive_ns
                            || (value.receive_ns == old.receive_ns && value != old)
                    })
                {
                    return Err("backward or conflicting official source receipt".into());
                }
                // Independent HTTP responses can queue behind newer market
                // events. Keep their true receipt and TTL; only application
                // time is monotone across the shared Core writer.
                self.clock(self.clock_ns.max(value.receive_ns))?;
                self.authority_faults.remove(&value.endpoint);
                self.authority_sources
                    .insert(value.endpoint.clone(), value.clone());
            }
            Event::FundingForecast(value) => {
                if value.rate_scale > 18
                    || value.next_funding_ms == 0
                    || self.funding_forecast.as_ref().is_some_and(|old| {
                        value.receive_ns < old.receive_ns || value.event_ms < old.event_ms
                    })
                {
                    return Err("invalid or backward public funding forecast".into());
                }
                self.clock(value.receive_ns)?;
                self.funding_forecast = Some(value.clone());
            }
            Event::OfficialMark(mark) => {
                if !mark.valid()
                    || self
                        .official_mark
                        .as_ref()
                        .is_some_and(|old| mark.receive_ns < old.receive_ns)
                {
                    return Err("invalid or backward official mark evidence".into());
                }
                self.clock(mark.receive_ns)?;
                self.official_mark = Some(mark.clone());
                self.observe_trading_loss(OperatingMark {
                    price_atoms: mark.price_atoms, receive_ns: mark.receive_ns, residual: mark.residual,
                })?;
                // Not account evidence: the account health stays and is
                // judged at this mark (`marked`), and so is the safety
                // interlock's view of it, as an account health at this mark
                // would be. Without the account health it rests on, the
                // interlock's view goes.
                if self.safety.health.is_some() {
                    if let Some(h) = self.account_basis().cloned() {
                        self.safety.health = Some(self.safety_health(&h)?);
                        if self.safety.check_margin().is_err() {
                            if self.health.is_some() {
                                self.halted.insert(MARGIN_COVERAGE_HALT.into());
                            } else {
                                // Lower bounds of a booked basis never
                                // latch the halt: the basis goes and the
                                // refresh decides on verified amounts.
                                self.safety.health = None;
                                self.booked = None;
                            }
                        }
                    } else {
                        self.safety.health = None;
                    }
                }
            }
            Event::PublicTrade(trade) => {
                self.clock(trade.receive_ns)?;
                if self
                    .last_public_trade
                    .as_ref()
                    .is_some_and(|t| trade.trade_id <= t.trade_id)
                {
                    return Err("public trade identifier regression".into());
                }
                if !trade.valid_amount() {
                    return Err("invalid public trade amount".into());
                }
                // Trade feed evidence only: account health is unaffected.
                // Every accepted print goes into the same bounded suffix.
                // Alternative kernels require their own decay and marks.
                // Compare with the latest strictly earlier exchange-time
                // quote. The current L2 may already contain this execution.
                let tick=self.book.units.tick;
                self.public_prints.trade_distance=self.public_sources.get(crate::input::PublicStream::AggregateTrade.source())
                    .filter(|c| c.last_receive_ns == trade.receive_ns && c.prints_continuous())
                    .and_then(|c| c.last.as_ref()).filter(|o| !o.historical)
                    .and_then(|o| o.transaction_ms).and_then(|ms|{
                    if tick<=0 || trade.price%tick!=0{return None}
                    self.public_prints.distance_before(ms,trade.side,trade.price/tick)
                });
                self.public_prints.record(self.sequence, trade);
                let units = *self.config.contract.units();
                let price_ticks = (trade.price % units.tick == 0).then(|| trade.price / units.tick);
                let ordinary = trade.normal_quantity
                    .filter(|q| q % units.lot == 0)
                    .map(|q| q / units.lot);
                if ordinary != Some(0) && let Some(ms) = self.execution.print_ms {
                    for (side, through) in self.service_through_ms.iter_mut().enumerate() {
                        if !matches!(trade.side, -1 | 1) || side == usize::from(trade.side > 0) {
                            *through = (*through).max(Some(ms));
                        }
                    }
                }
                self.last_public_trade = Some(trade.clone());
                // Its ordinary (non-RPI) lots serve the same-price queue
                // ahead of an own resting order, in the depth window its
                // exchange time puts it in (final design §6). The total
                // quantity is never taken for them.
                {
                    if let Some(px) = price_ticks && ordinary != Some(0) {
                        // The allocation law in force at the print and the
                        // resting side's best then (`ExecutionBelief::observe_trade`).
                        let installed = self.model.as_ref().filter(|_| self.model_unavailable.is_none());
                        let service = installed.and_then(|model| model.execution.service.as_ref());
                        // A newer native touch can precede this print even
                        // when the corresponding depth has not arrived.
                        // Never infer within-millisecond matching order.
                        let precedes_print = self.public_sources.get(crate::input::PublicStream::BookTicker.source())
                            .filter(|top| top.native_sequence.is_some_and(|id| id > self.book.sequence))
                            .and_then(|top| top.last.as_ref()?.transaction_ms)
                            .filter(|&ms| self.execution.print_ms.is_some_and(|print| ms < print)
                                && self.execution.depth_ms.is_some_and(|depth| depth <= ms))
                            .is_some();
                        let prior_top = if precedes_print {
                            self.economic_bbo_at(trade.receive_ns)?
                        } else { None };
                        let resting_best = if let Some(top) = prior_top {
                            Some(if trade.side > 0 { top.ask } else { top.bid })
                        } else if trade.side > 0 {
                            self.book.asks.first_key_value().map(|(price, _)| *price)
                        } else {
                            self.book.bids.last_key_value().map(|(price, _)| *price)
                        }.filter(|price| price % units.tick == 0).map(|price| price / units.tick);
                        self.execution.observe_trade(
                            trade.side, px,
                            ordinary, trade.trade_ids,
                            service, resting_best,
                            installed.and_then(|model| model.queue_filter_budget),
                        )?;
                    }
                }
                // The aggregate trade is an observed public event of the
                // installed market law.
                if let (Some(model), Some(market)) = (self.model.clone(), self.market.as_mut())
                    && self.model_unavailable.is_none()
                {
                    let lot = self.config.contract.units().lot;
                    Arc::make_mut(market).observe_trade(&model.market, trade, lot, self.public_prints.trade_distance)?;
                }
            }
            Event::HistoricalPublicTrade(trade) => {
                self.clock(trade.receive_ns)?;
                if !trade.valid_amount() {
                    return Err("invalid historical public trade amount".into());
                }
                // Kept in the WAL for conditional reconstruction; never
                // replace the latest causally available market trade.
            }
            Event::Ticker(ticker) => {
                self.clock(ticker.receive_ns)?;
                if self
                    .last_ticker
                    .as_ref()
                    .is_some_and(|t| ticker.receive_ns <= t.receive_ns)
                {
                    return Err("ticker timestamp regression".into());
                }
                if ticker.bid <= 0 || ticker.ask <= 0 || ticker.bid >= ticker.ask {
                    return Err("crossed or invalid ticker".into());
                }
                // Top-of-book evidence only: account health is unaffected.
                if let Some(cursor)=self.public_sources.get(crate::input::PublicStream::BookTicker.source())
                    && cursor.last_receive_ns==ticker.receive_ns && !cursor.identified_gap()
                    && let Some(id)=cursor.native_sequence
                    && let Some(ms)=cursor.last.as_ref().and_then(|o|o.transaction_ms)
                {
                    let own=self.own_displayed_bounds()?;
                    let units=self.config.contract.units();
                    let price=|side,p:i64,q:i64| {
                        let displayed=own.get(&(side,p)).copied().unwrap_or(0);
                        (p%units.tick==0 && i128::from(q)-displayed>=i128::from(units.lot)).then_some(p/units.tick)
                    };
                    let top=[price(1,ticker.bid,ticker.bid_quantity),price(-1,ticker.ask,ticker.ask_quantity)];
                    self.public_prints.note_touch(ms,id,top);
                }
                self.last_ticker = Some(ticker.clone());
            }
            Event::BookSnapshot(snapshot) => {
                self.clock(snapshot.receive_ns)?;
                self.book.snapshot(snapshot)?;
                self.public_prints.reset_depth(self.sequence.saturating_add(1));
                self.invalidate_account_basis();
            }
            Event::BookDelta(delta) => {
                self.clock(delta.receive_ns)?;
                let old = self.book.clone();
                let prior = self.external_touch().ok();
                if self.book.delta(delta).is_err() {
                    self.public_prints.reset_depth(self.sequence.saturating_add(1));
                    self.interrupt_observation("canonical depth discontinuity")?;
                    self.invalidate_account_basis();
                    if let Some(h) = &mut self.system_health {
                        h.book = crate::health::FeedHealth::invalid(
                            "canonical depth discontinuity".to_string(),
                        );
                    }
                } else {
                    let mut marks = Vec::new();
                    let next=self.external_touch_bounds().ok();
                    if let Some(ms)=self.execution.depth_ms{
                        let top=next.as_ref().map(|(a,b)|[
                            b.as_ref().is_none_or(|v|v.bid_ticks==a.bid_ticks).then_some(a.bid_ticks),
                            b.as_ref().is_none_or(|v|v.ask_ticks==a.ask_ticks).then_some(a.ask_ticks)
                        ]).unwrap_or([None,None]);
                        self.public_prints.note_touch(ms,delta.sequence,top);
                    }
                    if let (Some(prior), Some((next,_))) = (prior, next) {
                        let own = self.own_displayed_bounds()?;
                        let certain = self.own_displayed_certain()?;
                        let units = self.book.units;
                        for (bid, changes) in [(true, &delta.bids), (false, &delta.asks)] {
                            let sign = if bid { 1 } else { -1 };
                            // Book::delta has validated tick alignment and per-side
                            // uniqueness for this exact slice, including off-book prices.
                            for level in changes {
                                let px = level.price;
                                let key = (i64::from(sign), px);
                                if own.contains_key(&key) || certain.contains_key(&key) { continue; }
                                let at = |book| crate::control::execution::covered_depth_lots(book, sign, px, units.lot);
                                let (Some(left), Some(right)) = (at(&old), at(&self.book)) else { continue };
                                if left == right { continue; }
                                // A rise is located on the arriving ladder, a fall on
                                // the departing one. A fall can include executions.
                                let increase = right > left;
                                let anchor = if increase { &next } else { &prior };
                                let d = if bid { anchor.bid_ticks - px / units.tick } else { px / units.tick - anchor.ask_ticks };
                                let Ok(ticks) = u64::try_from(d) else { continue };
                                marks.push((crate::joint::hawkes::EventKind::NetDepth { bid, ticks, increase }, (right-left).abs()));
                            }
                        }
                    }
                    let marks = Arc::new(marks);
                    if !marks.is_empty() {
                        if let (Some(model), Some(market)) = (self.model.as_ref(), self.market.as_mut())
                            && self.model_unavailable.is_none()
                        {
                            Arc::make_mut(market).observe_depth_marks(&model.market, delta.receive_ns, &marks)?;
                        }
                        self.public_prints.replay.push(self.sequence, Excitation::Depth(delta.receive_ns, Arc::clone(&marks)));
                    }
                    self.public_prints.depth_packet = Some((self.sequence, delta.sequence, marks));
                }
            }
            Event::BookInvalid { reason } => {
                if reason.is_empty() {
                    return Err("empty book invalidation".into());
                }
                self.book.invalid = Some(reason.clone());
                self.interrupt_observation(reason)?;
                self.invalidate_account_basis();
                if let Some(h) = &mut self.system_health {
                    h.book = crate::health::FeedHealth::invalid(reason);
                }
            }
            Event::InstallModel { model, now_ns, memory_cut, cuts_verified } => {
                self.apply_model_install(model, *now_ns, *memory_cut, *cuts_verified)?;
            }
            Event::InstallControl { snapshot, now_ns, cuts_verified } => {
                self.clock(*now_ns)?;
                self.check_control_contract(snapshot)?;
                let model = self.model.as_deref().ok_or("control snapshot without an installed model")?;
                self.check_control_memory(model, snapshot, *now_ns)?;
                self.check_inventory_funding(snapshot, *now_ns)?;
                self.check_control_publication_order(snapshot, *now_ns)?;
                if let Some(installed) = &self.control {
                    let publication_time = snapshot.published_at_ns;
                    let installed_time = installed.published_at_ns;
                    let advances_cut = snapshot.evidence_through.sequence
                        > installed.evidence_through.sequence;
                    let reverify = publication_time == installed_time && *cuts_verified
                        && !self.control_cuts_verified && snapshot.sha256()? == installed.sha256()?;
                    if publication_time == installed_time && !advances_cut && !reverify {
                        return Err("control snapshot is stale or uncommitted".into());
                    }
                }
                self.control = Some(Arc::clone(snapshot));
                self.control_cuts_verified = *cuts_verified;
                self.last_decision = None;
            }
            Event::WithdrawControl { snapshot_sha256, now_ns } => {
                self.clock(*now_ns)?;
                let installed = self.control.as_ref().ok_or("no installed control to withdraw")?;
                if installed.sha256()? != *snapshot_sha256 {
                    return Err("control withdrawal does not bind the installed snapshot".into());
                }
                self.control_withdrawn_through_ns = Some(installed.published_at_ns);
                self.clear_control();
            }
            Event::SwitchModel { model, snapshot, now_ns, cuts_verified } => {
                self.clock(*now_ns)?;
                model.validate()?;
                self.check_model_contract(model)?;
                if self.model_fault.is_some() || self.model_unavailable.is_some() {
                    return Err("model switch requires a healthy epoch".into());
                }
                let previous = self.model.as_ref().ok_or("model switch lacks an installed model")?;
                if let Some(snapshot) = snapshot {
                    self.check_control_binding(model, snapshot)?;
                    self.check_control_memory(model, snapshot, *now_ns)?;
                    self.check_inventory_funding(snapshot, *now_ns)?;
                    self.check_control_publication_order(snapshot, *now_ns)?;
                }
                let previous_law = &previous.market;
                let law = &model.market;
                if !law.shares_memory_basis(previous_law) {
                    return Err("model switch cannot reuse the current market memory".into());
                }
                if !model.covers_model_evidence(previous) {
                    return Err("model switch has stale evidence".into());
                }
                let market = Arc::make_mut(self.market.as_mut().ok_or("model switch lacks market state")?);
                if market.degraded.is_some() {
                    return Err("model switch lacks covered market memory".into());
                }
                market.advance(previous_law, *now_ns)?;
                market.model_sha256 = model.sha256()?;
                self.model_epoch = self.model_epoch.checked_add(1).ok_or("model epoch overflow")?;
                self.model = Some(Arc::clone(model));
                self.model_cuts_verified = *cuts_verified;
                self.control = snapshot.clone();
                self.control_cuts_verified = *cuts_verified && snapshot.is_some();
                self.last_decision = None;
            }
            Event::Decision { record, now_ns } => {
                self.apply_decision(record, *now_ns)?;
            }
            Event::PublicHistoryOrigin { now_ns } => {
                self.clock(*now_ns)?;
                if self.model.is_some() {
                    return Err(
                        "an installed model epoch is retired, not rebased under its posterior"
                            .into(),
                    );
                }
                self.rebase_public_sources();
                // A reconstruction through an earlier cut predates this origin.
                self.public_prints.restart(self.sequence.saturating_add(1));
            }
            Event::RetireModel { reason, replacement_market, now_ns } => {
                self.clock(*now_ns)?;
                if reason.is_empty() || self.model.is_none() {
                    return Err("no installed model epoch to retire, or no reason".into());
                }
                if let Some(replacement) = replacement_market {
                    replacement.validate()?;
                }
                self.check_model_retirement(*now_ns)?;
                self.carried_memory = match (&self.model, &self.market, self.model_since_ns) {
                    (Some(model), Some(market), Some(formed_ns))
                        if market.degraded.is_none() && self.model_unavailable.is_none() =>
                    {
                        let p = &model.market.parameters;
                        // The state's memory sits at its last excitation;
                        // it is carried decayed to the retirement.
                        let mut memory = market.memory.clone();
                        let time = model.model_time(*now_ns)?;
                        if time > memory.time {
                            memory.advance(p, time)?;
                        }
                        Some(CarriedMemory {
                            beta: p.beta.clone(),
                            channels: p.channels.iter().map(|c| (c.kind, c.mark_scale)).collect(),
                            time_origin_ns: model.market.time_origin_ns,
                            at_ns: *now_ns,
                            h: memory.h,
                            formed_ns,
                            trades: market.trades,
                            last_trade_receive_ns: market.last_trade_receive_ns,
                            omitted_prehistory_from_ns: market.omitted_prehistory_from_ns,
                        })
                    }
                    _ => None,
                };
                self.clear_publication();
                self.model_fault = None;
                // A planned parameter change is not a missing trade. Keep
                // its suffix only if the outgoing memory was continuous.
                if replacement_market.is_none() || self.carried_memory.is_none() {
                    self.public_prints.restart(self.sequence.saturating_add(1));
                }
                self.model_unavailable = Some(format!("model epoch retired: {reason}"));
                self.replacement_market = replacement_market.clone();
                self.rebase_public_sources();
            }
            Event::FeedbackProtectionConfigured {
                cancel_ttl_ns,
                now_ns,
            } => {
                if *cancel_ttl_ns == 0 {
                    return Err("zero feedback cancel lifetime".into());
                }
                now_ns
                    .checked_add(*cancel_ttl_ns)
                    .ok_or("cancel deadline overflow")?;
                self.clock(*now_ns)?;
                if self.feedback_cancel_ttl_ns != *cancel_ttl_ns {
                    if self.last_decision.is_some() || self.protective_cancel_ttl_ns.is_some() {
                        self.protection_reason = Some("feedback lifetime changed".into());
                        self.protective_cancel_ttl_ns = Some(*cancel_ttl_ns);
                    }
                    self.last_decision = None;
                    self.feedback_cancel_ttl_ns = *cancel_ttl_ns;
                }
            }
            Event::ProtectiveCancelRequested {
                reason, cancel_ttl_ns, now_ns,
            } => {
                if *cancel_ttl_ns != self.feedback_cancel_ttl_ns {
                    return Err("protective cancel lifetime differs from feedback policy".into());
                }
                now_ns
                    .checked_add(*cancel_ttl_ns)
                    .ok_or("cancel deadline overflow")?;
                self.clock(*now_ns)?;
                self.last_decision = None;
                self.protection_reason = reason.clone();
                self.protective_cancel_ttl_ns = Some(*cancel_ttl_ns);
            }
            Event::DeadmanRequested { now_ns } => {
                self.clock(*now_ns)?;
                self.healthy(*now_ns)?;
                self.safety.tick(*now_ns / 1_000_000)?;
                self.safety
                    .request_renewal(self.config.contract.identity.rules_version)?;
            }
            Event::DeadmanConfirmed {
                now_ns,
                generation,
                countdown_ms,
            } => {
                self.clock(*now_ns)?;
                self.safety.tick(*now_ns / 1_000_000)?;
                self.safety.confirm_renewal(*generation, *countdown_ms)?;
            }
            Event::AuthorizeHandback { promoted_sequence } => {
                if !self.certified_stop() || *promoted_sequence == 0 || !self.halted.contains(WATCHDOG_TAKEOVER_HALT)
                    || self.handback_sequence.is_some() {
                    return Err("invalid watchdog handback authorization".into());
                }
                self.handback_sequence = Some(*promoted_sequence);
            }
            Event::Health(h) => {
                self.clock(h.observed_ns)?;
                if h.valid_until_ns <= h.observed_ns
                    || h.mark_price <= 0
                    || h.equity < 0
                    || h.free_margin < 0
                    || h.reserved_orders.is_some_and(|proof| {
                        proof.amount > h.equity - h.free_margin
                            || self.confirmed_order_margin(proof.amount) != Some(proof)
                    })
                    || h.reconciled_position != self.ledger.position
                    || self.ledger.missing_fees() != 0
                    || self
                        .health
                        .as_ref()
                        .is_some_and(|old| h.facts_version <= old.facts_version)
                    || self.outstanding_attempts().next().is_some()
                {
                    return Err("incomplete or stale reconciliation evidence".into());
                }
                if self.book.invalid.is_some()
                    || h.book_epoch != self.book.epoch
                    || h.book_sequence != self.book.sequence
                {
                    return Err("health evidence disagrees with canonical book".into());
                }
                if h.public_valid_until_ns <= h.observed_ns
                    || h.private_valid_until_ns <= h.observed_ns
                    || h.transport_valid_until_ns <= h.observed_ns
                    || h.book_epoch == 0
                    || h.book_sequence == 0
                {
                    return Err("invalid public/private transport health evidence".into());
                }
                if let Some(cut) = h.isolated_account
                    && h.position_equity != Some(cut.position_equity()?[0])
                {
                    return Err("isolated equity disagrees with its account cut".into());
                }
                self.safety.tick(h.observed_ns / 1_000_000)?;
                self.observe_trading_loss(OperatingMark {
                    price_atoms: h.mark_price, receive_ns: h.observed_ns, residual: None,
                })?;
                // No official mark can be newer than this health (the clock
                // is monotonic), so this is the health at its own mark.
                self.health = Some(h.clone());
                self.booked = None;
                self.safety.health = Some(self.safety_health(h)?);
                // Account facts are evidence. A breached margin
                // requirement latches a reduce-tier halt; rejecting the facts
                // would stop the service with the position still open.
                if self.safety.check_margin().is_err() {
                    self.halted.insert(MARGIN_COVERAGE_HALT.into());
                }
                if self.official_mark.is_none() {
                    self.official_mark = Some(crate::facts::OfficialMark {
                        price_atoms: h.mark_price,
                        receive_ns: h.observed_ns,
                        // Account health carries the mark in price atoms.
                        residual: None,
                    });
                }
                self.health = Some(h.clone());
                if self.recovery.as_ref().is_none_or(|r| !r.issues.is_empty()) {
                    return Err("health cannot bypass complete account reconciliation".into());
                }
                self.record_operating_venue_equity(h);
                self.activate_ready(h.observed_ns)?;
            }
            Event::CalibrationIndexBudget { .. } => {
                return Err("calibration index budget must be a standalone record".into());
            }
            Event::HealthSystem { health, receive_ns } => {
                self.clock(*receive_ns)?;
                self.system_health = Some(health.clone());
            }
            Event::Prepare {
                origin,plan,
                now_ns,
                expires_ns,
            } => {
                // External/manual plans cannot inject a parallel strategy.
                if plan
                    .commands
                    .iter()
                    .any(|c| !matches!(c.action, Action::Cancel { .. } | Action::Reduce { .. }))
                {
                    return Err("risk-increasing plans require the unified controller".into());
                }
                if !matches!(origin,CommandOrigin::CrossedBook|CommandOrigin::Protective) {
                    return Err("invalid standalone protection origin".into());
                }
                self.prepare(plan,*now_ns,*expires_ns,*origin,self.last_decision.as_ref().map(|d|d.sequence))?;
            }
            Event::SafeExit {
                exit,
                plan,
                now_ns,
                expires_ns,
            } => {
                if plan.commands.is_empty() {
                    return Err("empty safe-exit plan".into());
                }
                let first = match plan.commands.first() {
                    Some(command) => command.id,
                    None => self.next_command_id()?,
                };
                let expected_exit = self.exit_plan(*now_ns, first)?;
                let (expected, derived) = expected_exit.ok_or("no emergency is latched")?;
                if expected != *exit || derived != *plan {
                    return Err("safe-exit plan differs from the kernel derivation".into());
                }
                self.prepare(plan,*now_ns,*expires_ns,CommandOrigin::SafeExit,self.last_decision.as_ref().map(|d|d.sequence))?;
                self.last_decision = None;
            }
            Event::RequestCounters { time, counters } => {
                self.requests.budget.reconcile(*time, counters)?
            }
            Event::RequestObserved { time, used, request } => {
                self.requests.budget.observe(*time, used, request.as_deref())?
            }
            Event::VolumeProgress(progress) => {
                if progress.as_ref().is_some_and(|p| !p.matches_close(self)) {
                    return Err("volume progress does not match the reconciled closing cut".into());
                }
                Arc::make_mut(&mut self.config).volume_progress = progress.clone();
            }
            Event::ProtectRequests { costs } => self.requests.budget.protect(costs.clone())?,
            Event::RequestCooldown { until_server_ms } => {
                self.requests.budget.cooldown(*until_server_ms)
            }
            Event::RequestThrottled {
                upper_server_ms,
                retry_after_ms,
                ban,
            } => {
                self.requests
                    .budget
                    .throttled(*upper_server_ms, *retry_after_ms, *ban)?;
            }
            Event::RequestThrottleSettled { lower_server_ms } => {
                self.requests.budget.throttle_settled(*lower_server_ms)?
            }
            Event::ClearRequestCooldown {
                blocked_until_ms,
                note,
            } => {
                check_operator_note(note, "cooldown clear")?;
                self.requests.budget.clear_cooldown(*blocked_until_ms)?
            }
            Event::ClearOperatorHalt { reason, note } => {
                check_operator_note(note, "halt clear")?;
                if !OPERATOR_CLEARED_HALTS.contains(&reason.as_str()) {
                    return Err(format!(
                        "halt {reason} is not released by an operator (only {}); nothing was \
                         cleared",
                        OPERATOR_CLEARED_HALTS.join(", ")
                    ));
                }
                if !self.halted.contains(reason) {
                    return Err(format!("halt {reason} is not latched; nothing was cleared"));
                }
                self.halted.remove(reason);
                self.reduce_halts.remove(reason);
                // The operator checked the venue, not this kernel's account:
                // a complete reconciliation must follow before new risk.
                self.halted.insert("reconciliation_required".into());
                self.invalidate_account_basis();
                self.position_confirmed = false;
            }
            Event::ExpireUnsent { now_ns } => {
                self.clock(*now_ns)?;
                let expired: Vec<_> = self
                    .pending_commands()
                    .filter(|(_, c)| {
                        matches!(c.status, CommandStatus::Waiting | CommandStatus::Prepared)
                            && *now_ns >= c.expires_ns
                    })
                    .map(|(id, _)| id)
                    .collect();
                for id in expired {
                    self.abandon_unsent(id, None, "expired order missing")?;
                }
                self.activate_ready(*now_ns)?;
            }
            Event::WithdrawUnsent { command_id, now_ns, check_command_evidence } => {
                self.clock(*now_ns)?;
                let intent = self
                    .commands
                    .get(command_id)
                    .ok_or("unknown withdrawn command")?;
                if !matches!(
                    intent.status,
                    CommandStatus::Waiting | CommandStatus::Prepared
                ) {
                    return Err("only an unsent command can be withdrawn".into());
                }
                let eligibility = match intent.command.action {
                    Action::Post { .. } | Action::Amend { .. } => self.unsent_maker_eligibility(intent, *now_ns),
                    Action::Cancel { .. } if intent.status == CommandStatus::Prepared
                        && intent.economic_cancel_filled.is_some() => self.check_cancel_intent(intent, *now_ns),
                    _ => return Err("command has no withdrawable economic admission".into()),
                };
                let eligibility = eligibility.and_then(|()| {
                    if *check_command_evidence {
                        self.check_current_command_evidence(intent)?;
                    }
                    Ok(())
                });
                // Withdrawing an unsent command is always safe. The scheduler
                // also withdraws still-admissible Maker children once a
                // protective cancel is pending (Tokyo 06:13 UTC: stale feed
                // right after a decision); refusing that stopped the Trader.
                let reason = eligibility.err().unwrap_or_else(|| "withdrawn by protective scheduling".into());
                self.abandon_unsent(*command_id, Some(reason), "withdrawn order missing")?;
                self.activate_ready(*now_ns)?;
            }
            Event::Attempt {
                command_id, peer,
                now_ns,
                accounting_time,
            } => {
                self.clock(*now_ns)?;
                // The second reservation sees the first debit. Until its own
                // atomic debit succeeds it can be left Prepared without
                // changing either its command or the first reservation.
                self.safety.tick(*now_ns / 1_000_000)?;
                let mut paired_target = None;
                for (leg, command_id) in std::iter::once(command_id).chain(peer.iter()).enumerate() {
                    let intent = self
                        .commands
                        .get(command_id)
                        .ok_or("unknown command")?;
                    if intent.command.id != *command_id || intent.status != CommandStatus::Prepared
                        || intent.rule_version != self.config.contract.identity.rules_version
                    {
                        return Err("stale or already attempted intent".into());
                    }
                    let unsent = intent.attempted_ns.is_none() && intent.sent_ns.is_none();
                    if !unsent { return Err("prepared intent already attempted".into()); }
                    if *now_ns >= intent.expires_ns {
                        *withdraw = matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. }).then_some(*command_id);
                        return Err("intent expired before attempt".into());
                    }
                    match &intent.command.action {
                        Action::Cancel { .. } => self.check_cancel_intent(intent, *now_ns)?,
                        Action::Reduce { side, lots, .. } => {
                            let quantity = lots
                                .checked_mul(self.config.contract.units().lot)
                                .ok_or("reduce quantity overflow")?;
                            self.check_reduce(*command_id, *side, quantity)?;
                        }
                        Action::Post { .. } | Action::Amend { .. } => {
                            if let Err(failure) = self.maker_admission(intent, *now_ns, &mut paired_target) {
                                if leg == 1 && matches!(&failure, margin::MakerAdmission::Withdraw(_)) {
                                    break;
                                }
                                *withdraw = matches!(&failure, margin::MakerAdmission::Withdraw(_)).then_some(*command_id);
                                return Err(failure.reason());
                            }
                        }
                    }
                    if matches!(
                        intent.command.action,
                        Action::Post { .. } | Action::Amend { .. }
                    ) && (!self
                        .safety
                        .healthy(self.config.contract.identity.rules_version)
                        || !self.safety.armed())
                    {
                        return Err("independent health/deadman gate is not armed".into());
                    }
                    let (kind, purpose) = intent.cost_kind();
                    let Some(serial) = self.requests.admit_leg(
                        *command_id, kind, *accounting_time, purpose, leg == 1,
                    )? else { break };
                    let command = self.commands.get_mut(command_id).ok_or("missing command")?;
                    command.status = CommandStatus::Attempted;
                    command.attempted_ns = Some(*now_ns);
                    self.realized.attribution.exposure_bound(&command.command.action, command.decision_sequence, *now_ns);
                    command.request_serial = Some(serial);
                    let order_id = Self::command_order_id(&command.command);
                    self.refresh_own_displayed(order_id);
                }
            }
            Event::Sent { command_id, sent_ns } => {
                let intent = self.commands.get_mut(command_id).ok_or("sent command unknown")?;
                if intent.sent_ns.is_some() || intent.attempted_ns.is_none_or(|attempted| *sent_ns < attempted) {
                    return Err("socket handoff does not follow the command's one attempt".into());
                }
                intent.sent_ns = Some(*sent_ns);
                self.realized.attribution.exposure_bound(&intent.command.action, intent.decision_sequence, *sent_ns);
            }
            Event::Timeout { command_id } => {
                let intent = self.commands.get_mut(command_id).ok_or("unknown command")?;
                if !matches!(
                    intent.status,
                    CommandStatus::Attempted | CommandStatus::Unknown
                ) {
                    return Err("timeout without send attempt".into());
                }
                intent.status = CommandStatus::Unknown;
                self.requests.budget.mark_unknown(
                    &format!("core/{command_id}"),
                    intent.request_serial.ok_or("missing request serial")?,
                )?;
                let id = Self::command_order_id(&intent.command);
                self.orders
                    .get_mut(&id)
                    .ok_or("missing order")?
                    .order
                    .timeout();
                self.invalidate_account_basis();
                self.position_confirmed = false;
                self.halted.insert("reconciliation_required".into());
            }
            Event::Receipt(receipt) => return self.apply_receipt(receipt, None, joint_frame),
            Event::ReceiptObserved { receipt, receive_ns } => {
                return self.apply_receipt(receipt, Some(*receive_ns), joint_frame);
            }
            Event::OrderClosed {
                order_id,
                generation,
                total,
                filled,
                evidence,
            } => {
                if evidence.trim().is_empty() {
                    return Err("order close lacks venue evidence".into());
                }
                let managed = self
                    .orders
                    .get_mut(order_id)
                    .ok_or("closed order unknown")?;
                if managed.generation != *generation || managed.order.total != *total {
                    return Err("order close does not match the order's generation".into());
                }
                if managed.order.terminal {
                    return if managed.order.filled == *filled {
                        Ok(())
                    } else {
                        Err("closed order fill conflict".into())
                    };
                }
                if managed.order.pending != crate::orders::Pending::None {
                    return Err("order close with a command pending; its evidence decides".into());
                }
                // Same checks as a receipt: missing executions first.
                managed.order.reconcile(*total, *filled, true)?;
                self.refresh_order_indexes(*order_id);
                self.invalidate_account_basis();
                self.activate_ready(self.clock_ns)?;
            }
            Event::Fill { order_id, generation, trade } => {
                // What the account was judged on before this booking, at
                // its latest mark: the only base a booked basis may be
                // derived from (`State::carry_booked_fill`).
                let before = self.account_basis().and_then(|health| self.marked(health).ok());
                let order = self.orders.get_mut(order_id).ok_or("orphan execution")?;
                if trade.side != order.order.side {
                    return Err("execution side mismatch".into());
                }
                if trade.managed_order_id != Some(*order_id) {
                    return Err("fill evidence lacks its canonical managed-order identity".into());
                }
                let mut booked = trade.clone();
                if let Some(generation) = generation {
                    if booked.managed_order_generation.is_some_and(|known| known != *generation) {
                        return Err("fill generation conflicts with its persistent trade identity".into());
                    }
                    booked.managed_order_generation = Some(*generation);
                }
                // Amendments preserve the native order and its cumulative
                // filled quantity. Generation evidence controls FIFO attribution
                // only. Waiting for it here deadlocks an ACK that itself
                // supplies the effect time needed to identify the generation.
                let prior = self.ledger.lookup_trade(trade.id)?;
                let known_generation = prior.as_ref().and_then(|old| old.managed_order_generation);
                let attribution = booked.managed_order_generation;
                let fee_completed = prior.as_ref().is_some_and(|old| old.fee.is_none() && booked.fee.is_some());
                drop(prior);
                let position_delta = order.order.fill(trade.id, trade.quantity)?;
                let booked_delta = book_execution(&mut self.ledger, &mut self.config, booked)?;
                if booked_delta != position_delta {
                    return Err("ledger and order fill identity disagree".into());
                }
                if let Some(generation) = attribution && known_generation.is_none() {
                    self.execution.reached(OrderKey { id: *order_id, generation }, trade)?;
                    self.execution_inputs = None;
                }
                if booked_delta == 0 {
                    // Repeated history and private reports must not retire
                    // fresh account evidence unless the fee changed cash.
                    if fee_completed {
                        self.health = None;
                        self.safety.health = None;
                        // A zero Maker fee on the trade the booked basis
                        // waited for completes it; any other fee ends it.
                        self.settle_booked_fee(trade);
                    }
                    return Ok(());
                }
                let attributed = attribution == Some(order.generation);
                // An exact canonical execution changes inventory identically
                // across amendment generations. Preserve prior confirmation
                // only for native, identified trades. Never restore a lost
                // confirmation, carry margin, or infer FIFO from this fact.
                if !attributed && (trade.native_trade_id.is_none() || trade.forced_close_reason.is_some()) {
                    self.position_confirmed = false;
                    self.halted.insert("account_refresh_required".into());
                }
                order.order.close_if_filled();
                self.refresh_order_indexes(*order_id);
                // The booking changed position and cash exactly. What it
                // leaves unverified is the venue's free margin, the frozen
                // order margin and the isolated wallet, so the verified
                // health ends here. A Maker fill that extends the position
                // leaves lower bounds of them (the booked basis), on which
                // the review and pure unwinds continue; everything else
                // waits for the refresh.
                self.invalidate_account_basis();
                if attributed && let Some(before) = &before {
                    self.carry_booked_fill(before, trade, booked_delta);
                }
                self.settle_terminal_after_fact(*order_id, joint_frame)?;
                let booked_filled = self.orders[order_id].order.filled;
                let deferred: Vec<_> = self.pending_commands_for_order(*order_id)
                    .filter_map(|(_, intent)| {
                        let receipt = intent.receipt.as_ref()?;
                        (intent.resolved_evidence.is_none() && receipt.filled <= booked_filled)
                            .then(|| receipt.clone())
                    })
                    .collect();
                for receipt in deferred {
                    self.apply_scoped(&Event::Receipt(receipt), joint_frame)?;
                }
            }
            Event::Cash {
                id,
                delta,
                residual,
                capital,
            } => {
                self.ledger
                    .cash_flow(id.clone(), *delta, *residual, *capital)?;
                // Funding, a transfer or a fee adjustment changes equity in
                // a wallet only the next account read attributes.
                self.invalidate_account_basis();
            }
            Event::Trip { reason } | Event::TripReduce { reason } => {
                if reason.trim().is_empty() {
                    return Err("empty core halt reason".into());
                }
                self.halted.insert(reason.clone());
                if matches!(
                    reason.as_str(),
                    "private_connection_lost"
                        | "private_stream_gap"
                        | "private_sequence_unanchored"
                        | "private_evidence_invalid"
                ) {
                    self.interrupt_observation(reason)?;
                    // A generation acknowledged before any evidence stated
                    // its effect time waits for its private order event; the
                    // private stream that would carry it is broken, so its
                    // entry is not completed (final design §6): it has no
                    // queue law and may be cancelled once the account is
                    // reconciled.
                    let waiting: Vec<OrderKey> = self.execution.orders.iter()
                        .filter(|(key, belief)| belief.queue_entering && belief.queue_track.is_none()
                            && self.generation_effective_ms(key.id, key.generation).is_none())
                        .map(|(key, _)| key.clone()).collect();
                    if !waiting.is_empty() {
                        let orders = Arc::make_mut(&mut self.execution.orders);
                        for key in waiting {
                            if let Some(belief) = orders.get_mut(&key) {
                                belief.queue_entry = None;
                                belief.queue_entering = false;
                            }
                        }
                    }
                }
                if reason == WATCHDOG_TAKEOVER_HALT || reason == SHUTDOWN_HALT || reason == "driver_failure" {
                    self.handback_sequence = None;
                }
                // A new stop or takeover sweeps the venue again.
                if reason == SHUTDOWN_HALT || reason == WATCHDOG_TAKEOVER_HALT {
                    self.venue_sweep.ordinary_ns = None;
                    self.venue_sweep.algo_ns = None;
                }
                if matches!(event, Event::TripReduce { .. }) {
                    self.reduce_halts.insert(reason.clone());
                }
                self.invalidate_account_basis();
                self.safety.emergency_reason = Some(reason.clone());
                // An external fault may have hidden fills: cancel at once,
                // but reduce only after the position is reconciled again.
                self.position_confirmed = false;
            }
            Event::ClockDiscontinuity { .. } => {
                self.funding_forecast = None;
                self.interrupt_observation(
                    "physical time discontinuity requires conditional reconstruction",
                )?;
                self.invalidate_account_basis();
                self.position_confirmed = false;
                self.safety.confirmed = None;
                if self
                    .safety
                    .renewal
                    .as_ref()
                    .is_some_and(|r| r.confirmed_at_ms.is_some())
                {
                    self.safety.renewal = None;
                }
            }
            Event::ServiceIdentity { allocation_floor, source_commit, source_clean, approved_config_sha256 } => {
                let hex = |text: &str, length: usize| {
                    text.len() == length && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
                };
                if !(hex(source_commit, 40) || hex(source_commit, 64)) || !hex(approved_config_sha256, 64) {
                    return Err("service identity needs a hex source commit and configuration SHA-256".into());
                }
                // Reduce uses its command ID on the wire. Rotate both frontiers
                // atomically without changing any outstanding order identity.
                let floor = self.identity_watermarks.command
                    .max(self.identity_watermarks.order).max(*allocation_floor);
                self.identity_watermarks.command = floor;
                self.identity_watermarks.order = floor;
                self.previous_source_commit = None;
                self.service_identity = Some(ServiceIdentity {
                    sequence: self.sequence.checked_add(1).ok_or("identity sequence overflow")?,
                    source_commit: source_commit.clone(),
                    source_clean: *source_clean,
                    approved_config_sha256: approved_config_sha256.clone(),
                });
            }
            Event::BeginWarmup | Event::BeginPublicStudy => {
                let public = matches!(event, Event::BeginPublicStudy);
                if public && (self.config.mandate.operating.is_some() || self.adapter_binding.is_none()) {
                    return Err("public study requires a bound adapter without operating authority".into());
                }
                if self.service_identity.is_some() == public || self.position_confirmed || self.recovery.is_some()
                    || !self.halted.contains("reconciliation_required") || self.model.is_some()
                    || self.control.is_some() || self.learning_origin.is_some()
                {
                    return Err("warmup requires a fresh, reconciliation-locked session".into());
                }
                self.learning_origin = Some(self.identity_watermarks);
                self.public_prints.restart(self.sequence.saturating_add(1));
            }
            Event::ServiceStopped { clean } => {
                if *clean && !self.settled_after_sweeps(0) {
                    return Err("clean stop requires complete post-sweep reconciliation".into());
                }
                if *clean {
                    self.retire_quote_state();
                }
                self.service_stop = Some(ServiceStop {
                    sequence: self.sequence.checked_add(1).ok_or("stop sequence overflow")?,
                    clean: *clean,
                });
            }
            Event::BeginSession => {
                self.calibration_index_budget = None;
                self.previous_service_stop = self.service_stop.take();
                // A new run states its own identity.
                // Preserve the last source across repeated crashes before
                // ServiceIdentity, without carrying its runtime privileges.
                if let Some(identity) = self.service_identity.take() {
                    self.previous_source_commit = Some(identity.source_commit);
                }
                self.funding_forecast = None;
                self.venue_sweep = Default::default();
                let command_ids: Vec<_> = self.pending_commands().map(|(id, _)| id).collect();
                for id in command_ids {
                    let intent = self
                        .commands
                        .get_mut(&id)
                        .ok_or("missing retained intent")?;
                    if matches!(
                        intent.status,
                        CommandStatus::Waiting | CommandStatus::Prepared
                    ) {
                        self.abandon_unsent(id, None, "missing unsent order")?;
                    } else if intent.status == CommandStatus::Attempted {
                        intent.status = CommandStatus::Unknown;
                        let id = Self::command_order_id(&intent.command);
                        self.orders
                            .get_mut(&id)
                            .ok_or("missing restarted order")?
                            .order
                            .timeout();
                    }
                }
                self.requests.budget.after_restart();
                self.recovery = None;
                self.safety.restart();
                self.last_decision = None;
                self.health = None;
                self.booked = None;
                self.position_confirmed = false;
                self.halted.insert("reconciliation_required".into());
            }
        }
        self.advance_sequence()
    }

    pub(super) fn advance_sequence(&mut self) -> Result<()> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("core state sequence overflow")?;
        Ok(())
    }
}
