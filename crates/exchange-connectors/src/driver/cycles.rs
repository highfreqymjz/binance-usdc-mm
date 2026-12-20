use super::*;

// Keep a post-Attempt full cycle until it finishes. Emergency reads may
// start before the entire request interval is visible. Only the kernel
// decides whether the resulting evidence actually settles the command.
fn needs_post_attempt_read(attempt: u64, in_flight: Option<u64>) -> bool {
    in_flight.is_none_or(|started| started <= attempt)
}

#[test]
fn abandoned_full_read_does_not_claim_a_terminal_attempt() {
    assert!(needs_post_attempt_read(10, Some(9)));
    assert!(needs_post_attempt_read(10, Some(10)));
    assert!(!needs_post_attempt_read(10, Some(11)));
    assert!(needs_post_attempt_read(10, None));
}

fn urgent_read(terminal: Option<u64>, stopping: bool, ledger_halt: bool) -> bool {
    terminal.is_some() || (stopping && ledger_halt)
}

// Advance one ordinary start per clean reconciliation. An abandoned
// attempt consumes the advance too. Never borrow a terminal/sweep slot.
fn advance_account_read(halted: bool, last_start: Option<u64>, clean: Option<u64>) -> bool {
    halted && last_start.zip(clean).is_some_and(|(start, completed)| start < completed)
}

#[test]
fn account_trip_can_spend_only_an_available_ordinary_start() {
    let ms = 1_000_000u64;
    let starts = [705, 12023].map(|t| t * ms).into();
    assert!(advance_account_read(true, Some(12023), Some(12252)));
    assert!(!advance_account_read(false, Some(12023), Some(12252)));
    assert!(!advance_account_read(true, Some(19917), Some(12252)));
    assert!(!advance_account_read(true, Some(12023), None));
    assert!(full_slot_available(&starts, 19917 * ms, 60000, 15001, false).unwrap());
    let consumed = [705, 12023, 19917, 34919].map(|t| t * ms).into();
    assert!(!full_slot_available(&consumed, 35000 * ms, 60000, 15001, false).unwrap());
    assert!(full_slot_available(&consumed, 35000 * ms, 60000, 15001, true).unwrap());
}

fn full_slot_available(
    starts: &std::collections::VecDeque<u64>, now: u64, window_ms: u64, spacing_ms: u64, urgent: bool,
) -> Result<bool> {
    use crate::binance_request_load::{per_window, scheduled_starts, Work};
    let window = window_ms.checked_mul(1_000_000).ok_or("request window overflow")?;
    let bound = if urgent {
        scheduled_starts(Work::Full, window_ms, spacing_ms)?
    } else {
        per_window(window_ms, spacing_ms)?
    };
    let oldest = usize::try_from(bound - 1).ok().and_then(|index| starts.iter().rev().nth(index));
    Ok(oldest.is_none_or(|&at| now.saturating_sub(at) > window))
}

#[test]
fn shutdown_after_reduce_fill_keeps_burst_budget_until_reconciled() {
    // 446e43e7: after the private fill the command no longer needs to
    // be present for the ledger halt to request a complete snapshot.
    let ms = 1_000_000u64;
    let mut starts = [75785, 90790, 105796, 120802, 123940].map(|t| t * ms).into();
    let fits = |starts: &_, t, urgent| full_slot_available(starts, t * ms, 60000, 15001, urgent).unwrap();
    assert!(!fits(&starts, 124348, urgent_read(None, false, true)));
    assert!(!fits(&starts, 150790, urgent_read(None, true, false)));
    assert!(fits(&starts, 150791, false));
    assert!(fits(&starts, 124348, urgent_read(None, true, true)));
    starts.extend([124349, 124350, 124351].map(|t| t * ms));
    assert!(!fits(&starts, 124352, urgent_read(Some(124348), true, true)));
}

impl Driver {
    /// Whether a due deadman renewal may be sent now: admitted at `now`, it
    /// completes within `maximum_admission_ms`, before any health deadline
    /// (`deadman_write_fits`). When it does not, the renewal is skipped,
    /// never a fatal stop: not renewing is the safe direction (the venue
    /// countdown runs out sooner, and quoting stops once the last confirmed
    /// renewal ages out). Health is then refreshed by an immediate recovery
    /// cycle, once per health observation so a health that cannot get
    /// fresher (e.g. a stale heartbeat) does not spin recovery. A
    /// configuration that passes `daemon::validate_execution_timing` does
    /// not get here in steady state.
    pub(super) fn renewal_fits_health(&mut self, engine: &Engine, now: u64) -> Result<bool> {
        let admission_ns = self
            .config
            .maximum_admission_ms
            .checked_mul(1_000_000)
            .ok_or("write bound overflow")?;
        let health = engine.state().health.as_ref();
        if engine.state().renewal_health_deadline(now, admission_ns, false)?.is_some() {
            return Ok(true);
        }
        let observed = health.map(|h| h.observed_ns);
        if self.refresh_forced_for != Some(observed) {
            self.refresh_forced_for = Some(observed);
            self.last_recovery_ns = 0;
            self.runlog.emit(
                crate::runlog::Event::new(
                    crate::runlog::Category::Gate,
                    crate::runlog::Reason::DeadmanRenewalLost,
                )
                .wal_seq(engine.wal_sequence())
                .detail("renewal skipped: health or safety proof missing within admission window; refreshing"),
            );
        }
        Ok(false)
    }
    // A delayed fee or terminal event may complete an already Unknown
    // cancel or amendment. The authoritative snapshot must start after Attempt.
    pub(super) fn terminal_request_upper(&self, state: &mm_core::engine::State) -> Option<u64> {
        state.outstanding_attempts().filter_map(|(id, intent)| {
            use mm_core::engine::{CommandOrigin, CommandStatus};
            use mm_core::joint::control::Action;
            if intent.status != CommandStatus::Unknown { return None; }
            let attempt = intent.attempted_ns?;
            match intent.command.action {
                Action::Cancel { key } | Action::Amend { key, .. }
                    if intent.origin != CommandOrigin::SafeExit
                        && state.orders.get(&key.id).is_some_and(|m| m.generation == key.generation
                            && m.order.terminal && m.order.filled == m.order.total) => {}
                Action::Reduce { .. } if intent.origin == CommandOrigin::SafeExit => {}
                _ => return None,
            }
            let request = state.requests.budget.reservations.get(&format!("core/{id}"))?;
            if intent.request_serial != Some(request.serial) { return None; }
            let upper = request.interval.upper_ms;
            // The spacing clock accounts for load, not evidence. An abandoned
            // read consumes its slot but cannot suppress a still-needed retry.
            if !needs_post_attempt_read(attempt, self.recovery.as_ref().map(|r| r.started_ns())) {
                return None;
            }
            Some(upper)
        }).max()
    }
    /// A due light refresh runs if `auto_recovery::refresh_refusal` allows it;
    /// otherwise a full cycle within the validated load and backoff.
    /// A full cycle that is needed but not yet allowed waits: meanwhile
    /// health is not renewed and runs out, the safe direction.
    pub(super) fn next_cycle(
        &self,
        engine: &Engine,
        session: &Session,
        now: u64,
        due: bool,
        history_end_ms: u64,
    ) -> Result<Option<Cycle>> {
        let light = &self.config.recovery.light;
        let spacing = light
            .full_spacing_ms
            .checked_mul(1_000_000)
            .ok_or("full spacing overflow")?;
        let state = engine.state();
        // Advance full reads for terminal fills and unresolved safety reductions.
        // This changes scheduling only. No local evidence resolves a request.
        let scheduled = self.last_full_started_ns.is_none_or(|started|
            now.saturating_sub(started) >= spacing);
        let terminal = self.terminal_request_upper(state);
        // Both history windows are half-open. An earlier snapshot cannot
        // cover the charged request and would consume the only burst slot.
        if terminal.is_some_and(|upper| history_end_ms <= upper)
            && self.last_full_started_ns.is_some() && !self.config.emergency_only
            && !state.halted.contains("shutdown_requested")
            && state.reduce_reconciliation_required_after().is_none()
        {
            return Ok(None);
        }
        // A private terminal fill may retire the Reduce intent before the
        // next scheduler turn. Only full reconciliation clears the ledger
        // halt. Keep its burst eligibility independent of command lifetime.
        let stopping = self.config.emergency_only || state.halted.contains("shutdown_requested");
        let urgent = urgent_read(terminal, stopping, state.halted.contains("reconciliation_required"));
        // Count all starts, even expired/abandoned ones. Advancing may use
        // unused slots, never increase the validated load in any window.
        // Stop and sweep explicitly clear last_full_started_ns for a mandatory read.
        let advance = advance_account_read(
            state.halted.contains("account_refresh_required"),
            self.last_full_started_ns,
            state.recovery.as_ref().filter(|r| r.issues.is_empty()).map(|r| r.completed_ns),
        );
        let mut full_ready = (scheduled || urgent || advance) && self.backoff.ready(now);
        if full_ready && self.last_full_started_ns.is_some() {
            let query = state.requests.command_costs.get("query").ok_or("missing query costs")?;
            for (name, limit) in &state.requests.budget.limits {
                if !name.starts_with("x-mbx-used-weight-") && !query.get(name).is_some_and(|&n| n > 0) {
                    continue;
                }
                if !full_slot_available(&self.full_starts, now, limit.window_ms, light.full_spacing_ms, urgent)? {
                    full_ready = false;
                    break;
                }
            }
        }
        if !full_ready && (!due || self.full_required) {
            return Ok(None);
        }
        let read_rules = full_ready && self.rules_due(engine, now)?;
        if urgent || advance || self.full_required || read_rules
            || (full_ready && crate::auto_recovery::full_refresh_due(engine.state(), &self.config.recovery, now))
        {
            return Ok(full_ready.then_some(Cycle::Full { read_rules }));
        }
        if crate::auto_recovery::refresh_refusal(engine.state(), session, &self.config.recovery, now).is_err() {
            return Ok(full_ready.then_some(Cycle::Full { read_rules }));
        }
        if !due {
            return Ok(None);
        }
        // A periodic light wave cannot reconcile an outstanding first
        // attempt. Keep the certified sibling eligible for normal dispatch
        // until the answer or either deadline. No grant is extended and
        // forced reads (last_recovery_ns == 0) still take precedence.
        if self.last_recovery_ns != 0
            && let Some(first) = &self.sent_leg
            && !session.account_update_pending()
            && engine.state().halted.is_empty()
            && engine.state().system_health.as_ref().is_some_and(|h| h.account.is_healthy(now))
            && Self::prepared_sibling(engine.state(), first, now).is_some()
        {
            return Ok(None);
        }
        let refresh = self.config.recovery.refresh_ms.checked_mul(1_000_000)
            .ok_or("refresh interval overflow")?;
        let state = engine.state();
        let booking = state.operating_ledger.last_booking_sequence();
        let mut start = LightStart { actual_ns: now, virtual_ns: now, booking, reason: LightReason::Periodic };
        if let Some(last) = self.last_light {
            // TRADE_LITE can invalidate health before the fee-bearing
            // report. A read then cannot grant health and the matching
            // private event will invalidate the read cursors. Save the
            // accelerated slot for a complete booking. The periodic path
            // still detects missing reports and escalates discrepancies.
            let settled = state.health.is_none() && booking.is_some()
                && state.ledger.missing_fees() == 0 && state.position_confirmed
                && !session.account_update_pending() && state.halted.is_empty()
                && state.unsettled_terminal_reports().next().is_none()
                // An attempt awaiting its answer changes the open orders
                // under the reads, and the health they would grant is
                // refused while one is outstanding. A command not yet
                // attempted changes nothing at the venue: an admitted Maker
                // write goes before the refresh (`maker_write_ready`), any
                // other waits for its own conditions, not these reads.
                && state.outstanding_attempts().next().is_none();
            let periodic = now.saturating_sub(last.actual_ns) >= refresh;
            if settled && booking != last.booking {
                start.reason = LightReason::Booked;
            } else if settled && last.reason == LightReason::Conflicted && booking == last.booking {
                start.reason = LightReason::Retry;
            } else if !periodic {
                return Ok(None);
            }
            start.virtual_ns = now.max(last.virtual_ns.checked_add(refresh)
                .ok_or("light schedule overflow")?);
            // Virtual starts are spaced by d. Real starts in W therefore
            // fit in W + LIGHT_ADVANCES*d. New confirmed fills and a
            // conflicted read draw from the same bounded advances.
            let debt = start.virtual_ns - now;
            let limit = crate::binance_request_load::LIGHT_ADVANCES.checked_mul(refresh)
                .ok_or("light refresh advance overflow")?;
            if debt > limit {
                return Ok(None);
            }
        }
        Ok(Some(Cycle::Light(start)))
    }
    /// Reuse exchangeInfo only if it covers the next scheduled full cycle and its reads.
    fn rules_due(&self, engine: &Engine, now: u64) -> Result<bool> {
        let endpoint = "/fapi/v1/exchangeInfo";
        if engine.state().authority_faults.contains_key(endpoint) {
            return Ok(true);
        }
        let light = &self.config.recovery.light;
        let through = light
            .full_refresh_ms
            .checked_add(self.config.recovery.maximum_cycle_ms)
            .and_then(|ms| ms.checked_mul(1_000_000))
            .and_then(|ns| now.checked_add(ns))
            .ok_or("rules refresh horizon overflow")?;
        Ok(engine
            .state()
            .authority_sources
            .get(endpoint)
            .is_none_or(|facts| {
                facts.rate_limits.is_empty()
                    || facts.receive_ns > now
                    || facts.valid_until_ns.is_none_or(|until| through >= until)
            }))
    }
    /// The cycle in flight, if any, is given up (`detail` says why): its
    /// runlog record, marked `light` for a light refresh.
    pub(super) fn note_abandoned_in_flight(&mut self, engine: &Engine, detail: &str) {
        if self.refresh.is_some() {
            self.note_refresh(
                engine,
                crate::runlog::Reason::RecoveryAbandoned,
                Some(detail),
            );
        } else if self.recovery_round.is_some() {
            self.note_recovery_failed(engine, detail);
        }
    }
    pub(super) fn note_refresh(&mut self, engine: &Engine, reason: crate::runlog::Reason, detail: Option<&str>) {
        self.log_cycle(engine, reason, true, detail);
    }
    pub(super) fn log_cycle(&mut self, engine: &Engine, reason: crate::runlog::Reason, light: bool, detail: Option<&str>) {
        use crate::runlog::{Category, Event};
        let service = engine.state().last_service_id;
        let mut event = Event::new(Category::Recovery, reason).wal_seq(engine.wal_sequence());
        if light {
            event = event.value("light", 1u64);
        }
        if reason == crate::runlog::Reason::RecoveryStarted {
            self.recovery_round = Some((Instant::now(), service));
        } else if let Some((started, first)) = self.recovery_round.take() {
            event = event
                .value(
                    "duration_ns",
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                )
                .value("requests", service.saturating_sub(first));
        } else if !light && detail.is_none() {
            return;
        }
        if let Some(detail) = detail {
            event = event.detail(detail);
        }
        self.runlog.emit(event);
    }
}
