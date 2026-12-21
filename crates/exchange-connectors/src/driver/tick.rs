use super::*;

fn is_maker_write(intent: &mm_core::engine::Intent) -> bool {
    use mm_core::joint::control::Action;
    matches!(intent.command.action, Action::Post { .. } | Action::Amend { .. })
}

impl Driver {
    // Discarding a history cut consumes its start slot. A later one must
    // still fit under the existing rules and reconciliation certificates.
    fn history_can_yield(&self, engine: &Engine, session: &Session, now: u64) -> Result<bool> {
        let policy = &self.config.recovery;
        let retry = policy.light.full_spacing_ms.checked_mul(1_000_000)
            .and_then(|ns| now.checked_add(ns)).ok_or("full retry deadline overflow")?;
        Ok(engine.state().outstanding_attempts().next().is_none()
            && crate::auto_recovery::refresh_refusal(engine.state(), session, policy, retry).is_ok())
    }


    /// The Maker write `Engine::next_work` hands off at `now`, when it goes
    /// before the account reads of a light refresh. New risk is open at
    /// this turn, its route is up, and one of:
    /// - Verified health with a light wave in flight: the wave is yielded
    ///   only when the next periodic wave (`refresh_ms` after this one's
    ///   start) still completes, within `recovery.maximum_cycle_ms`, inside
    ///   the health now held. The cadence is derived so that two waves fit
    ///   in one health (`daemon::derive_network_timing`); the first may
    ///   be yielded to a write, as own activity under its reads would cost
    ///   it anyway, the last never. A periodic wave due to start is checked
    ///   before opening any read, retaining one full recovery cycle.
    /// - Booked basis after a Maker fill (no verified health): the write
    ///   is a pure unwind and goes first while the basis stays valid
    ///   through its admission bound (`maximum_admission_ms`) and one
    ///   recovery cycle, so the refresh it delays still fits.
    /// Cancels and reductions are not asked here: `safe_exit` sends them
    /// ahead of every account read.
    fn maker_write_ready(&self, engine: &Engine, now: u64, risk_open: bool, scheduled: Option<u64>, wave_ns: Option<u64>) -> Result<Option<u64>> {
        if !risk_open || self.config.emergency_only || crate::session::quote_read_only() {
            return Ok(None);
        }
        let state = engine.state();
        let Some(command_id) = scheduled else { return Ok(None) };
        let Some(intent) = state.commands.get(&command_id) else { return Ok(None) };
        if !is_maker_write(intent) || !self.route_ready(intent) {
            return Ok(None);
        }
        let recovery = &self.config.recovery;
        // An old in-flight wave must not reserve a deadline in the past.
        // The next read starts after both its cadence and this admission.
        let after_ms = |at: u64, ms: u64| ms.checked_mul(1_000_000)
            .and_then(|ns| at.checked_add(ns)).ok_or("write and refresh margin overflow");
        let admitted = after_ms(now, self.config.maximum_admission_ms)?;
        let read_at = if state.health.is_some() {
            // Only an already opened read consumed a cadence slot.
            // A due but unopened wave can start right after admission.
            match wave_ns {
                Some(wave) => admitted.max(after_ms(wave, recovery.refresh_ms)?),
                None => admitted,
            }
        } else {
            admitted
        };
        let through = after_ms(read_at, recovery.maximum_cycle_ms)?;
        Ok(state.account_basis().is_some_and(|health| !health.expired(through)).then_some(command_id))
    }

    /// Hands the scheduler's command to its writer. True when a dispatch
    /// started; false when the command waits, was withdrawn or was refused
    /// before any write.
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &mut self,
        engine: &mut Engine,
        session: &Session,
        command_id: u64,
        risk_open: bool,
        accounting_policy: &mm_core::input::AccountingTimePolicy,
        time: TimeRange,
        timestamp: u64,
        mut admission: crate::execution::AdmissionTrace,
    ) -> Result<bool> {
        let intent = engine.state().commands.get(&command_id);
        if intent.is_some_and(|i| !self.route_ready(i)) {
            return Ok(false);
        }
        let increases_risk = intent.is_some_and(is_maker_write);
        if increases_risk && crate::session::quote_read_only() {
            self.withdraw_command(engine, command_id, self.clock.now_ns()?)?;
            return Ok(false);
        }
        let (timestamp, time) = if increases_risk {
            if !risk_open { return Ok(false); }
            let Some(sample) = self.command_sample(engine.state(), accounting_policy, true)?
                else { return Ok(false) };
            sample
        } else {
            (timestamp, time)
        };
        admission.submit_ns = self.clock.now_ns()?;
        admission.prior_publications = engine.journal_fsyncs().saturating_sub(admission.prior_publications);
        match self.start_dispatch(engine, session, command_id, time, timestamp) {
            Ok(()) => {
                for task in self.dispatch.iter_mut().chain(self.staged_leg.iter_mut()) {
                    task.admission = Some(admission);
                }
                Ok(true)
            }
            // Shared usage can change between selection and Attempt.
            // Only an unadmitted command can wait for a fresh check.
            Err(reason) if budget_refused(&reason)
                && engine.state().commands.get(&command_id).is_some_and(|intent|
                    intent.status == mm_core::engine::CommandStatus::Prepared) => Ok(false),
            Err(reason) => {
                if reason != crate::execution::WRITE_NOT_COVERED {
                    return Err(reason);
                }
                // Expired intents follow the normal ExpireUnsent path.
                let checked = self.clock.now_ns()?;
                if engine.state().commands.get(&command_id).is_some_and(|intent|
                    intent.status == mm_core::engine::CommandStatus::Prepared
                        && checked < intent.expires_ns)
                {
                    self.last_recovery_ns = 0;
                }
                Ok(false)
            }
        }
    }

    pub(crate) fn tick_with_ingress(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        allow_new_risk: bool,
    ) -> Result<Option<crate::execution::DispatchOutcome>> {
        if !self.hold_bound {
            let hold = self.hold.clone();
            engine.set_before_fact(std::sync::Arc::new(move || hold.hold()));
            self.hold_bound = true;
        }
        let driver_ns = self.clock.now_ns()?;
        let publications = engine.journal_fsyncs();
        self.note_command_session(engine)?;
        self.reads.collect_abandoned(engine)?;
        let reserve_start_ns = self.clock.now_ns()?;
        let before_reserve = engine.journal_fsyncs();
        let protection_ready = self.protect_requests(engine)?;
        let reserve_published = engine.journal_fsyncs() != before_reserve;
        let protected_ns = self.clock.now_ns()?;
        let before_clock = engine.journal_fsyncs();
        if self.dispatch.is_none()
            && !self.protection.write_pending()
            && self.last_renew.elapsed().as_millis() >= u128::from(self.config.lease_ms / 3)
        {
            let sample = self.clock.fencing_sample()?;
            let lease = self.authority.renew(
                &self.config.owner,
                self.term,
                &sample,
                self.config
                    .lease_ms
                    .checked_mul(1000000)
                    .ok_or("lease overflow")?,
            )?;
            // What was left of the lease when it was renewed, at the clock's
            // upper bound (the bound the renewal itself checks against).
            self.lease_margins.push(self.lease_until_ns.saturating_sub(sample.upper_ns));
            self.lease_until_ns = lease.valid_until_ns;
            self.last_renew = Instant::now();
        }
        let lease_done_ns = self.clock.now_ns()?;
        let timestamp = crate::rest::system_wall_ms()?;
        // A bounded worker owns the sending lock while its HTTP request is
        // in flight. It must not also suspend canonical timeout, clock-result
        // or health processing. Only starting another authority-bound request
        // waits for that lock; a finished clock measurement is always polled.
        let mutation_inflight = self.mutation_inflight();
        self.check_clock(
            engine,
            session,
            Instant::now(),
            timestamp,
            self.bootstrap_proof.is_some() && !mutation_inflight,
        )?;
        let now = self.clock.now_ns()?;
        let clock_done_ns = now;
        let clock_publications = engine.journal_fsyncs().saturating_sub(before_clock);
        for id in engine.state().expired_attempts(now) {
            // The active writer may already hold a timely answer. Its
            // bounded poll below owns both completion and timeout.
            if self.dispatch.iter().chain(self.sent_leg.iter()).chain(self.staged_leg.iter()).any(|task| task.command_id() == id) {
                continue;
            }
            engine.apply(mm_core::engine::Event::Timeout { command_id: id })?;
        }
        if mutation_inflight {
            session.refresh_health(engine, now)?;
        }
        if self.protection.pending_write_kind() == Some(Kind::Deadman)
            && (self.config.emergency_only
                || engine.state().renewal_health_deadline(
                    now,
                    u64::try_from(self.client.timeout().as_nanos())
                        .map_err(|_| "deadman timeout overflow")?,
                    true,
                )?.is_none())
        {
            self.protection.cancel_unsent();
        }
        // Apply an early answer before granting the still-unsent peer.
        // A clean ACK may preserve its valuation. A fill or rejection cannot.
        if let Some(first) = &mut self.sent_leg && let Some(outcome) = first.poll(engine)? {
            self.send_trace = Some(first.trace());
            self.sent_leg = None;
            if let Some(peer)=&self.dispatch { peer.bind_peer(None); }
            return Ok(Some(outcome));
        }
        if let Some(task) = &mut self.dispatch {
            if let Some(outcome) = task.poll(engine)? {
                self.send_trace = Some(task.trace());
                self.dispatch = self.staged_leg.take();
                if let Some(peer)=&self.dispatch {
                    // No successful first handoff. Retire its paused peer
                    // through the ordinary not-sent receipt path.
                    if peer.cancel_unsent() {
                        use crate::runlog::{Category, Event, Reason};
                        self.runlog.emit(Event::new(Category::Command, Reason::CommandRevokedAfterAttempt)
                            .command(peer.command_id()).state_sequence(engine.state().sequence)
                            .detail("paired writer ended before handoff"));
                    }
                    self.hold.bind(peer);
                }
                return Ok(Some(outcome));
            }
            if self.sent_leg.is_some() || self.config.emergency_only
                || Self::prepared_sibling(engine.state(), task, now).is_none()
            {
                return Ok(None);
            }
            // The WS writer has released its authority guard, journaled
            // Sent and found no answer. Keep its waiter, never resend it.
            self.sent_leg = self.dispatch.take();
        }
        if let Some(first) = &self.sent_leg
            && (self.config.emergency_only || Self::prepared_sibling(engine.state(), first, now).is_none())
        {
            return Ok(None);
        }
        let accounting_policy = self.accounting_policy(engine.state())?;
        let time = accounting_policy.range(timestamp)?;
        if self.bootstrap_proof.is_none() {
            let proof = crate::bootstrap::prepare(
                engine, &self.config.bootstrap, time,
            )?;
            crate::bootstrap::commit(engine, &proof)?;
            self.bootstrap_proof = Some(proof);
        }
        let windows_start_ns = self.clock.now_ns()?;
        let before_windows = engine.journal_fsyncs();
        self.bootstrap_proof.as_ref().ok_or("bootstrap proof absent")?.ensure_windows(engine, time)?;
        let windows_published = engine.journal_fsyncs() != before_windows;
        if !self.initial_clock_verified {
            return Ok(None);
        }
        if time.lower_ms < engine.state().requests.budget.blocked_until_ms
            && !self.protection.write_pending()
        {
            return Ok(None);
        }
        if engine.state().requests.budget.has_retirable_requests(time)? {
            engine.apply(mm_core::engine::Event::RetireRequests { time })?;
        }
        let now = self.clock.now_ns()?;
        // Protection has its own one-slot worker and never waits for a slow
        // recovery read. Completion is committed only by this writer.
        let next_id = engine.state().next_command_id()?;
        // Feed health is derived from committed facts when a frame is
        // applied; a recovery committed between frames leaves it describing
        // the account before it. Derive it now, so the scheduler and the
        // kernel's own checks judge the same health.
        if !self.protection.write_pending() {
            session.refresh_health(engine, now)?;
        }
        // A pending protective write holds this process's sending lock. Reacquiring
        // that lock would mistake our own valid write for watchdog failure;
        // no new request is admitted until its completion below is collected.
        let protection_pending = self.protection.write_pending();
        let watchdog_ready = !protection_pending
            && match self.watchdog_ready() {
                Ok(()) => true,
                Err(reason) => {
                    if self.watchdog_seen && !engine.state().halted.contains("watchdog_unavailable") {
                        eprintln!("watchdog unavailable: {reason}");
                    }
                    false
                }
            };
        self.watchdog_check = (!protection_pending && !self.config.emergency_only)
            .then_some((now, watchdog_ready));
        // A watchdog seen ready again lets the next complete reconciliation
        // release a `watchdog_unavailable` latched by a transient miss; one
        // that stays unavailable keeps it, and with it every new risk off.
        session.set_clear_watchdog_halt_on_reconcile(watchdog_ready && !self.config.emergency_only);
        if watchdog_ready && !self.config.emergency_only {
            self.watchdog_seen = true;
        } else if !watchdog_ready
            && !protection_pending
            && self.watchdog_seen
            && !engine.state().halted.contains("watchdog_unavailable")
        {
            // A lost independent protector freezes risk and lets the existing
            // deadman expire. The same loop keeps cancel/reconcile available.
            engine.apply(mm_core::engine::Event::Trip {
                reason: "watchdog_unavailable".into(),
            })?;
        }
        // next_work includes current command evidence and joint risk. Reuse
        // its Submit only at the identical writer sequence and scheduler time.
        let selected_at = engine.state().sequence;
        let checked_ns = self.clock.now_ns()?;
        let mut selected = None;
        let mut unchanged_work = None;
        let protective_write = if let Some(kind) = self.protection.pending_write_kind() {
            Some(kind)
        } else {
            match engine.next_work(now, next_id)? {
                Work::Submit { command_id } => {
                    selected = Some(command_id);
                    None
                }
                // Protective work must progress even with an account read
                // pending or the ordinary quote worker blocked.
                Work::ProtectiveCancel { plan, expires_ns } => {
                    engine.apply(mm_core::engine::Event::Prepare {
                        origin:mm_core::engine::CommandOrigin::Protective,
                        plan, now_ns:now, expires_ns,
                    })?;
                    return Ok(None);
                }
                Work::Withdraw {command_id} => {
                    self.withdraw_command(engine,command_id,now)?;
                    return Ok(None);
                }
                Work::RenewDeadman
                    if watchdog_ready
                        && now >= self.renewal_deferred_until_ns
                        && self.renewal_fits_health(engine, now)? =>
                {
                    Some(Kind::Deadman)
                }
                Work::CancelAllVenue { algo }
                    if !engine.state().pending_commands().any(|(id, intent)| {
                            self.route_ready(intent) && engine.state().safety_sendable(id, now)
                        }) =>
                {
                    Some(if algo { Kind::CancelAllAlgoOrders } else { Kind::CancelAllOrders })
                }
                other => {
                    unchanged_work = Some(other);
                    None
                }
            }
        };
        if let Some(kind) = protective_write {
            self.poll_protection(engine, session, kind, time, timestamp)?;
            return Ok(None);
        }
        let admission = crate::execution::AdmissionTrace {
            lease_done_ns, clock_done_ns, clock_publications, windows_start_ns, windows_published,
            driver_ns, reserve_start_ns, reserve_published, protected_ns, ready_ns: now, checked_ns,
            selected_ns: self.clock.now_ns()?, submit_ns: 0, prior_publications: publications,
        };
        // Safe exit outranks recovery: a prepared cancel/reduce is sent, and
        // the kernel's next emergency step is journaled, before account reads.
        if self.safe_exit(engine, session, now, time, timestamp)? {
            return Ok(None);
        }
        if self.verify_identities(engine, session, now, time, timestamp)? {
            return Ok(None);
        }
        // Neither light reads nor a snapshot begun before the cancel
        // Attempt can settle it. Discard only the incomplete read set.
        if (self.refresh.is_some() || self.recovery.is_some())
            && self.terminal_request_upper(engine.state()).is_some()
        {
            self.note_abandoned_in_flight(engine, "terminal order requires post-attempt evidence");
            self.reads.abandon(engine)?;
            self.recovery = None;
            self.refresh = None;
            self.full_required = true;
        }
        if let Some(required_after) = engine.state().reduce_reconciliation_required_after()
            && (self.refresh.is_some() || self.recovery.as_ref().is_some_and(|cycle| {
                cycle.started_ns() <= required_after
            }))
        {
            self.note_abandoned_in_flight(engine, "reduction refusal requires a later full reconciliation");
            self.reads.abandon(engine)?;
            self.recovery = None;
            self.refresh = None;
            self.full_required = true;
        }
        // A Maker write the scheduler hands off at this turn was admitted on
        // facts the kernel holds now (`Engine::next_work`): the account
        // reads of a light refresh add nothing to it, and waiting for them
        // only ages its price (Tokyo 2026-12-17 02:40 UTC: 0.48 s behind a
        // refresh, the touch moved). Where `maker_write_ready` allows, it
        // goes first. A light refresh in flight is then given up, never
        // left to compare reads taken without the order against a kernel
        // that has it; nothing was renewed, and the next light refresh
        // reads again at its cadence or within the bounded advances
        // (`next_cycle`). Only scheduled history reads with a still-valid
        // clean account basis may yield. Mandatory recovery never yields.
        let risk_open = allow_new_risk && watchdog_ready && protection_ready;
        if selected.is_some() && !self.full_required && !session.account_update_pending()
            && (engine.state().health.is_none()
                || ((self.refresh.is_some() || self.recovery.is_some()) && self.last_recovery_ns != 0))
            && (self.recovery.is_none() || self.history_can_yield(engine, session, now)?)
            && let Some(command_id) = self.maker_write_ready(engine, now, risk_open,
                selected.filter(|_| engine.state().sequence == selected_at),
                self.last_light.map(|wave| wave.actual_ns))?
            && self.submit(engine, session, command_id, risk_open, &accounting_policy, time, timestamp, admission)?
        {
            if self.recovery.take().is_some() {
                self.reads.abandon(engine)?;
                self.note_recovery_failed(engine, "admitted maker write invalidates scheduled history reads");
            } else if self.refresh.take().is_some() {
                if let Some(start) = self.last_light.as_mut()
                    && start.booking.is_some()
                    && matches!(start.reason, LightReason::Booked | LightReason::Periodic)
                {
                    start.reason = LightReason::Conflicted;
                }
                self.reads.abandon(engine)?;
                self.note_refresh(engine, crate::runlog::Reason::RecoveryAbandoned,
                    Some("admitted maker write precedes the light refresh; retry on fresh reads"));
            }
            return Ok(None);
        }
        let private_ready = engine
            .state()
            .source_sequences
            .contains_key("private/transport");
        let book_usable = recovery_book_usable(engine.state(), now);
        if private_ready && book_usable {
            let interval = self
                .config
                .recovery
                .refresh_ms
                .checked_mul(1_000_000)
                .ok_or("recovery interval overflow")?;
            // Trip already invalidates health. Persistent operational halts
            // (shutdown/takeover) must not cause an endless recovery loop after
            // a successful account check and starve the safety continuation.
            let due = engine.state().health.is_none()
                || session.account_update_pending()
                || now.saturating_sub(self.last_recovery_ns) >= interval;
            if self.recovery.is_none() && self.refresh.is_none() {
                match self.next_cycle(engine, session, now, due, timestamp)? {
                    Some(Cycle::Full { read_rules }) => {
                        self.recovery = Some(crate::auto_recovery::Recovery::new(
                            self.config.recovery.clone(),
                            now,
                            timestamp,
                            read_rules,
                        )?);
                        self.last_full_started_ns = Some(now);
                        let longest = engine.state().requests.budget.limits.values()
                            .map(|l| l.window_ms).max().ok_or("missing request limits")?
                            .checked_mul(1_000_000).ok_or("request window overflow")?;
                        while self.full_starts.front().is_some_and(|&at| now.saturating_sub(at) > longest) {
                            self.full_starts.pop_front();
                        }
                        self.full_starts.push_back(now);
                        self.note_recovery(engine, crate::runlog::Reason::RecoveryStarted);
                    }
                    Some(Cycle::Light(start)) => {
                        // Admit before opening a periodic read whose evidence
                        // the write would invalidate. Leave the refresh due:
                        // no consumed read slot, no renewed account authority.
                        if matches!(start.reason, LightReason::Periodic)
                            && self.last_recovery_ns != 0
                            && !session.account_update_pending()
                            && engine.state().health.is_some()
                            && let Some(command_id) = self.maker_write_ready(engine, now, risk_open,
                                selected.filter(|_| engine.state().sequence == selected_at),
                                None)?
                            && self.submit(engine, session, command_id, risk_open, &accounting_policy, time, timestamp, admission)?
                        {
                            return Ok(None);
                        }
                        self.refresh = Some(crate::auto_recovery::Refresh::new(
                            self.config.recovery.clone(),
                            now,
                        ));
                        self.last_light = Some(start);
                        self.note_refresh(engine, crate::runlog::Reason::RecoveryStarted, None);
                    }
                    None => {}
                }
            }
            if self.recovery.is_some() || self.refresh.is_some() {
                let mut io = RecoveryTransport {
                    accounting: self.accounting_policy(engine.state())?,
                    client: &self.client,
                    credentials: &self.credentials,
                    authority: &self.authority,
                    config: &self.config,
                    term: self.term,
                    clock: &self.clock,
                    maximum_bytes: self.maximum_bytes,
                    proof: self.bootstrap_proof.as_ref().ok_or("bootstrap proof absent")?,
                    reads: &mut self.reads,
                    commands: self.command_io.clone(),
                    command_sending: self.command_sending.is_some(),
                };
                if let Some(mut refresh) = self.refresh.take() {
                    let progress = match refresh.step(engine, session, &mut io) {
                        Ok(progress) => progress,
                        Err(reason)
                            if reason == crate::service::READ_PENDING
                                || budget_refused(&reason) =>
                        {
                            self.refresh = Some(refresh);
                            return Ok(None);
                        }
                        Err(reason) if recovery_cycle_failed(&reason) => {
                            // Nothing was renewed; the next light refresh
                            // retries while the current grant lasts.
                            self.reads.abandon(engine)?;
                            self.note_refresh(
                                engine,
                                crate::runlog::Reason::RecoveryAbandoned,
                                Some(&reason),
                            );
                            return Ok(None);
                        }
                        Err(reason) => return Err(reason),
                    };
                    match progress {
                        crate::auto_recovery::RefreshProgress::Pending => {
                            self.refresh = Some(refresh)
                        }
                        crate::auto_recovery::RefreshProgress::Retry => {
                            // A periodic wave can overlap a private order
                            // or balance acknowledgement after the last
                            // booking. That cursor change need not book cash.
                            // Allow the same one-shot retry after that
                            // conflict, never a retry of the retry. The
                            // settled predicate and virtual debt still apply.
                            if let Some(start) = self.last_light.as_mut()
                                && start.booking.is_some()
                                && matches!(start.reason, LightReason::Booked | LightReason::Periodic)
                            {
                                start.reason = LightReason::Conflicted;
                            }
                            // The account pair can disagree while other
                            // requests from this wave are still in flight.
                            self.reads.abandon(engine)?;
                            self.note_refresh(engine, crate::runlog::Reason::RecoveryAbandoned,
                                Some("account activity during light refresh; retry on fresh reads"));
                        }
                        crate::auto_recovery::RefreshProgress::Renewed => {
                            crate::stage_marks::stamp(crate::stage_marks::Mark::Reconciled);
                            self.last_recovery_ns = now;
                            self.note_refresh(
                                engine,
                                crate::runlog::Reason::RecoveryCompleted,
                                None,
                            );
                        }
                        crate::auto_recovery::RefreshProgress::Escalate(reason) => {
                            self.reads.abandon(engine)?;
                            self.full_required = true;
                            self.last_recovery_ns = 0;
                            self.note_refresh(
                                engine,
                                crate::runlog::Reason::RecoveryAccountChanged,
                                Some(&reason),
                            );
                        }
                    }
                    return Ok(None);
                }
                let mut recovery = self.recovery.take().ok_or("recovery absent")?;
                let progress = match recovery.step(engine, session, &mut io) {
                    Ok(progress) => progress,
                    Err(reason)
                        if reason == crate::service::READ_PENDING || budget_refused(&reason) =>
                    {
                        self.recovery = Some(recovery);
                        return Ok(None);
                    }
                    Err(reason) if recovery_cycle_failed(&reason) => {
                        // The cycle's reads are incomplete: nothing of it was
                        // committed and the account stays as locked as it
                        // was. A read still in flight is abandoned (its
                        // attempt stays unresolved). Retried after the same
                        // growing delay as an account change, and bounded
                        // by the same halt; a fatal stop here would leave
                        // resting orders to the venue countdown.
                        // Nothing was learned about the account: whether a
                        // full cycle is required is as it was before.
                        self.reads.abandon(engine)?;
                        self.last_recovery_ns = 0;
                        let limit = self.backoff.changed(now, &self.config)?;
                        self.note_recovery_failed(engine, &reason);
                        if limit && !engine.state().halted.contains(RECOVERY_NOT_CONVERGING_HALT) {
                            engine.apply(mm_core::engine::Event::Trip {
                                reason: RECOVERY_NOT_CONVERGING_HALT.into(),
                            })?;
                        }
                        return Ok(None);
                    }
                    Err(reason) => return Err(reason),
                };
                match progress {
                    crate::auto_recovery::Progress::Pending => self.recovery = Some(recovery),
                    crate::auto_recovery::Progress::Recovered => {
                        self.last_recovery_ns = now;
                        self.backoff.recovered();
                        self.full_required = false;
                        crate::stage_marks::stamp(crate::stage_marks::Mark::Reconciled);
                        self.note_recovery(engine, crate::runlog::Reason::RecoveryCompleted);
                    }
                    crate::auto_recovery::Progress::PrivateActivity
                        if !self.full_required
                            && crate::auto_recovery::refresh_refusal(
                                engine.state(), session, &self.config.recovery, now,
                            ).is_ok() =>
                    {
                        // A scheduled history check overlapped an ordinary
                        // execution. No new proof, no change to its expiry,
                        // and no evidence that the account failed to converge.
                        self.reads.abandon(engine)?;
                        self.note_recovery_failed(engine, "private activity during scheduled full recovery");
                    }
                    crate::auto_recovery::Progress::PrivateActivity
                    | crate::auto_recovery::Progress::AccountChanged => {
                        self.reads.abandon(engine)?;
                        // Retried after a growing delay, not at once: a
                        // difference that persists (e.g. an order the venue
                        // closed without a record recovery can read) would
                        // otherwise rerun every cycle without pause.
                        self.last_recovery_ns = 0;
                        self.full_required = true;
                        let limit = self.backoff.changed(now, &self.config)?;
                        self.note_recovery(engine, crate::runlog::Reason::RecoveryAccountChanged);
                        if limit && !engine.state().halted.contains(RECOVERY_NOT_CONVERGING_HALT) {
                            engine.apply(mm_core::engine::Event::Trip {
                                reason: RECOVERY_NOT_CONVERGING_HALT.into(),
                            })?;
                        }
                    }
                }
                return Ok(None);
            }
        }
        if self.config.emergency_only
            && engine.state().pending_commands().any(|(_, i)| {
                i.status == mm_core::engine::CommandStatus::Prepared
                    && is_maker_write(i)
            })
        {
            return Err("watchdog cannot submit risk-increasing commands".into());
        }
        let command = self.next_safety_command(engine.state(), now)
            .or_else(|| selected.filter(|_| engine.state().sequence == selected_at));
        // Reuse even a non-submit result only on the original scheduler cut.
        let work = if let Some(command_id) = command {
            Work::Submit { command_id }
        } else if engine.state().sequence == selected_at && let Some(work) = unchanged_work {
            work
        } else {
            engine.next_work(now, engine.state().next_command_id()?)?
        };
        match work {
            mm_core::engine::Work::Submit { command_id } => {
                self.submit(engine, session, command_id, risk_open, &accounting_policy, time, timestamp, admission)?;
                Ok(None)
            }
            mm_core::engine::Work::ProtectiveCancel { plan, expires_ns } => {
                engine.apply(mm_core::engine::Event::Prepare {
                    origin:mm_core::engine::CommandOrigin::Protective,
                    plan,
                    now_ns: now,
                    expires_ns,
                })?;
                Ok(None)
            }
            mm_core::engine::Work::ExpireUnsent { at_ns } => {
                self.expire_unsent(engine, at_ns)?;
                Ok(None)
            }
            mm_core::engine::Work::Withdraw { command_id } => {
                self.withdraw_command(engine, command_id, now)?;
                Ok(None)
            }
            mm_core::engine::Work::Emergency { plan, .. } if !plan.commands.is_empty() => {
                self.plan_exit(engine, now)?;
                Ok(None)
            }
            _ => Ok(None),
        }
    }
}
