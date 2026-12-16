use super::*;

impl Driver {
    /// Reserve the actual bounded protection plan before normal risk work.
    /// A configuration that cannot fit it locks risk while the existing
    /// safety scheduler continues to cancel, reconcile and reduce.
    pub(super) fn protect_requests(&self, engine: &mut Engine) -> Result<bool> {
        let state = engine.state();
        let footprint = state.protection_order_scope().and_then(|count| {
            crate::binance_request_load::protection_footprint(&state.config, &state.requests, count)
        });
        let update = footprint.and_then(|costs| {
            if costs.iter().any(|(key, cost)| {
                engine
                    .state()
                    .requests
                    .budget
                    .limits
                    .get(key)
                    .is_none_or(|limit| *cost > limit.capacity)
            }) {
                return Err(
                    "bounded protection request footprint exceeds configured capacity".into(),
                );
            }
            Ok(costs)
        });
        match update {
            Ok(costs) => {
                // Durable failure is not a policy refusal. Propagate it so the
                // independent protection takes over; never mask a broken WAL.
                if costs != engine.state().requests.budget.protected {
                    engine.apply(mm_core::engine::Event::ProtectRequests { costs })?;
                }
                Ok(true)
            }
            Err(reason) => {
                if !engine
                    .state()
                    .halted
                    .contains("protection_budget_unavailable")
                {
                    engine.apply(mm_core::engine::Event::Trip {
                        reason: "protection_budget_unavailable".into(),
                    })?;
                    self.runlog.emit(
                        crate::runlog::Event::new(
                            crate::runlog::Category::Gate,
                            crate::runlog::Reason::RecoveryAbandoned,
                        )
                        .wal_seq(engine.wal_sequence())
                        .detail(&reason),
                    );
                }
                Ok(false)
            }
        }
    }
    pub(super) fn poll_protection(
        &mut self,
        engine: &mut Engine,
        session: &Session,
        kind: Kind,
        time: TimeRange,
        timestamp: u64,
    ) -> Result<()> {
        let countdown = engine.state().config.safety_policy.countdown_ms;
        let wire = match kind {
            Kind::Deadman => crate::service::deadman_request(session.binding(), countdown)?,
            Kind::CancelAllOrders => crate::service::sweep_request(session.binding(), false)?,
            Kind::CancelAllAlgoOrders => crate::service::sweep_request(session.binding(), true)?,
            _ => return Err("invalid protective service task".into()),
        };
        let proof = crate::service::WriteAuthority {
            kind,
            path: self.config.authority.clone(),
            owner: self.config.owner.clone(),
            term: self.term,
            maximum_bytes: self.maximum_bytes,
            clock: self.clock.clone(),
            watchdog: if kind == Kind::Deadman { self.watchdog.clone() } else { None },
        };
        let options = self.config.dispatch_options(&self.authority, self.term, self.maximum_bytes, time, timestamp)?;
        let before = self.protection.completed_id();
        match self.protection.poll(
            engine,
            session.binding(),
            &wire,
            true,
            &self.client,
            &self.credentials,
            options,
            &self.clock,
            Some(proof),
        ) {
            Ok(response) => {
                let id = self.protection.completed_id().ok_or("protective service id missing")?;
                if !engine.state().services.get(&id).is_some_and(|record| record.attempt.kind == kind) {
                    return Err("protective response does not match its durable attempt".into());
                }
                let validation = if kind == Kind::Deadman {
                    crate::service::validate_deadman_response(session.binding(), countdown, &response)
                } else {
                    crate::service::validate_sweep_response(&response)
                };
                if let Err(reason) = validation {
                    engine.apply(mm_core::engine::Event::ServiceResult {
                        id,
                        evidence_hash: None,
                    })?;
                    return Err(reason);
                }
                let now_ns = self.clock.now_ns()?;
                let evidence_hash = crate::hash(&response.body);
                let event = if kind == Kind::Deadman {
                    mm_core::engine::Event::ServiceRenewed {
                        id,
                        now_ns,
                        countdown_ms: countdown,
                        evidence_hash,
                    }
                } else {
                    mm_core::engine::Event::VenueCancelled {
                        id,
                        algo: kind == Kind::CancelAllAlgoOrders,
                        now_ns,
                        evidence_hash,
                    }
                };
                if let Err(reason) = engine.apply(event) {
                    engine.apply(mm_core::engine::Event::ServiceResult { id, evidence_hash: None })?;
                    if kind != Kind::Deadman {
                        return Err(reason);
                    }
                    self.note_renewal_lost(engine, &reason);
                } else if kind == Kind::CancelAllAlgoOrders {
                    // The last sweep invalidates even an otherwise complete
                    // pre-sweep account read. Start a full cycle on this cut.
                    self.note_abandoned_in_flight(engine, "venue sweeps completed");
                    if self.recovery.is_some() || self.refresh.is_some() {
                        self.reads.abandon(engine)?;
                    }
                    self.recovery = None;
                    self.refresh = None;
                    self.full_required = true;
                    self.last_full_started_ns = None;
                    self.last_recovery_ns = 0;
                }
            }
            Err(reason) if kind == Kind::Deadman && reason == crate::service::RENEWAL_PROOF_EXPIRED => {
                // The transport clock advanced after scheduling, before
                // ServiceAttempt. There is no attempt or answer to settle.
                self.last_recovery_ns = 0;
                self.note_renewal_lost(engine, &reason);
            }
            Err(reason) if reason == crate::service::READ_PENDING => {}
            Err(reason) if budget_refused(&reason) => {
                if kind != Kind::Deadman {
                    return Ok(());
                }
                // Recheck at the earliest charged window boundary or delivery
                // deadline. A venue cooldown cannot be shortened by either.
                let requests = &engine.state().requests;
                let budget = &requests.budget;
                let costs = kind.costs(requests)?;
                let mut delay = self.config.scheduling.delivery_margin_ms;
                for (pool, cost) in &costs {
                    if *cost == 0 { continue; }
                    let limit = budget.limits.get(pool).ok_or("deadman limit absent")?;
                    let offset = time.lower_ms.checked_rem(limit.window_ms)
                        .ok_or("invalid deadman request window")?;
                    delay = delay.min(limit.window_ms - offset);
                }
                let retry_ns = delay.max(budget.blocked_until_ms.saturating_sub(time.lower_ms))
                    .checked_mul(1_000_000)
                    .ok_or("renewal retry duration overflow")?;
                self.renewal_deferred_until_ns = self.clock.now_ns()?.checked_add(retry_ns)
                    .ok_or("protective service retry overflow")?;
                self.note_renewal_lost(engine, &reason);
            }
            Err(reason) if kind == Kind::Deadman
                && renewal_lost(engine, before, self.protection.completed_id()) =>
            {
                self.note_renewal_lost(engine, &reason);
            }
            Err(reason) => return Err(reason),
        }
        Ok(())
    }
}
