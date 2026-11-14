//! Single-owner scheduler driver. No alternative strategy or quote calculation.
use crate::{
    Result,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    rest::Client,
    session::Session,
};
use mm_core::{
    engine::Engine,
    fencing::{Authority, ClockSample},
    handoff::MonotonicClock,
    request_budget::TimeRange,
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    time::{Instant, SystemTime, UNIX_EPOCH},
};
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bootstrap: crate::bootstrap::Policy,
    pub recovery: crate::auto_recovery::Policy,
    #[serde(default)]
    pub emergency_only: bool,
    pub authority: PathBuf,
    pub owner: String,
    pub clock_epoch: String,
    pub lease_ms: u64,
    pub maximum_admission_ms: u64,
    pub server_uncertainty_ms: u64,
    /// Interval between re-measurements of the venue clock offset
    /// (Binance; `clock_check`). Must be positive.
    #[serde(default = "default_clock_check_interval_ms")]
    pub clock_check_interval_ms: u64,
    /// Test builds only: skip the venue request-load check
    /// (`request_load::check`) for a test that runs on a scaled clock. The
    /// field does not exist outside tests, so a production configuration
    /// naming it is refused (`deny_unknown_fields`).
    #[cfg(test)]
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) unchecked_venue_load: bool,
}
fn default_clock_check_interval_ms() -> u64 {
    crate::clock_check::DEFAULT_CLOCK_CHECK_INTERVAL_MS
}
#[derive(Clone)]
pub struct Clock {
    pub origin: Instant,
    pub base_ns: u64,
    pub epoch: String,
}
impl MonotonicClock for Clock {
    fn now_ns(&mut self) -> Result<u64> {
        self.base_ns
            .checked_add(
                u64::try_from(self.origin.elapsed().as_nanos()).map_err(|_| "clock overflow")?,
            )
            .ok_or("clock overflow".into())
    }
    fn fencing_sample(&mut self) -> Result<ClockSample> {
        let mut ts = std::mem::MaybeUninit::<libc::timespec>::uninit();
        // CLOCK_MONOTONIC shares an origin across local processes and is not
        // advanced or rolled back by NTP/wall-clock corrections.
        let result = unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, ts.as_mut_ptr()) };
        if result != 0 {
            return Err("shared monotonic clock unavailable".into());
        }
        // Successful clock_gettime initialized the complete timespec.
        let ts = unsafe { ts.assume_init() };
        let n = u64::try_from(ts.tv_sec)
            .ok()
            .and_then(|s| s.checked_mul(1_000_000_000))
            .and_then(|n| {
                u64::try_from(ts.tv_nsec)
                    .ok()
                    .and_then(|ns| n.checked_add(ns))
            })
            .ok_or("shared clock overflow")?;
        Ok(ClockSample {
            epoch: self.epoch.clone(),
            lower_ns: n,
            upper_ns: n,
        })
    }
}
pub struct Driver {
    bootstrap_proof: Option<crate::bootstrap::Proof>,
    bootstrapped: bool,
    recovery: Option<crate::auto_recovery::Recovery>,
    /// The light refresh in progress (`recovery.light`).
    refresh: Option<crate::auto_recovery::Refresh>,
    /// With light refreshes: a full cycle is needed before the next light
    /// refresh (start of the run, a light refresh's escalation, a failed or
    /// unconverged cycle). Cleared by a recovered full cycle.
    full_required: bool,
    /// Start of the last full cycle: full cycles start at most once per
    /// `full_spacing_ms`.
    last_full_started_ns: Option<u64>,
    /// When a full cycle last proved the commission rate.
    last_commission_ns: Option<u64>,
    /// When a full cycle last proved the instrument rules.
    last_rules_ns: Option<u64>,
    /// Start of the last light refresh: light refreshes start at most once
    /// per `refresh_ms`, even when health is cleared in between.
    last_light_started_ns: Option<u64>,
    last_recovery_ns: u64,
    /// The health observation (`observed_ns`) for which a skipped deadman
    /// renewal last forced a recovery cycle (`renewal_fits_health`).
    refresh_forced_for: Option<Option<u64>>,
    /// No renewal is attempted before this (a renewal the request budget
    /// refused).
    renewal_deferred_until_ns: u64,
    /// Spacing of recovery cycles that keep ending in `AccountChanged`.
    backoff: RecoveryBackoff,
    reads: crate::service::AsyncReads,
    protection: crate::service::AsyncReads,
    dispatch: Option<crate::execution::AsyncDispatch>,
    config: Config,
    authority: Authority,
    term: u64,
    credentials: Credentials,
    client: Client,
    clock: Clock,
    last_renew: Instant,
    maximum_bytes: usize,
    runlog: crate::runlog::RunLog,
    // Start time and service id of the open recovery round, for its record.
    recovery_round: Option<(Instant, u64)>,
    /// Periodic venue clock check (Binance only).
    clock_check: Option<crate::clock_check::ClockCheck>,
    /// Times the periodic clock measurements.
    probe: ClockProbe,
}
/// Local wall clock (UTC ms) that times the venue clock measurements: the
/// send and receive times around each Binance `GET /fapi/v1/time`. Outside
/// tests `ClockProbe::system` is the only constructor.
#[derive(Clone)]
pub(crate) struct ClockProbe {
    wall_ms: std::sync::Arc<dyn Fn() -> Result<u64> + Send + Sync>,
}
impl ClockProbe {
    pub(crate) fn system() -> Self {
        Self {
            wall_ms: std::sync::Arc::new(crate::rest::system_wall_ms),
        }
    }
    /// A scripted wall clock (test builds only).
    #[cfg(test)]
    pub(crate) fn scripted(wall_ms: impl Fn() -> Result<u64> + Send + Sync + 'static) -> Self {
        Self {
            wall_ms: std::sync::Arc::new(wall_ms),
        }
    }
    pub(crate) fn wall_ms(&self) -> Result<u64> {
        (self.wall_ms)()
    }
}
/// What the driver reaches the venue with, built by its caller: the REST
/// client (also used for the startup clock query), the account
/// credentials, and the wall clock that times clock measurements. The
/// driver itself reads no environment variable and opens no client.
pub(crate) struct Link {
    pub client: Client,
    pub credentials: Credentials,
    pub probe: ClockProbe,
}
impl Driver {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_claim(
        config: Config,
        binding: &Binding,
        origin: Instant,
        base_ns: u64,
        timeout_ms: u64,
        maximum_bytes: usize,
        delivery_budget_ms: u64,
        claimed: Option<u64>,
        link: Link,
    ) -> Result<Self> {
        if config.owner.is_empty()
            || config.clock_epoch.is_empty()
            || config.maximum_admission_ms < timeout_ms
            || config.lease_ms
                <= config
                    .maximum_admission_ms
                    .checked_mul(3)
                    .ok_or("lease bound overflow")?
        {
            return Err("invalid driver lease/write bounds".into());
        }
        let Link {
            client,
            credentials,
            probe,
        } = link;
        // The lease and admission bounds above assume this client's timeout.
        if client.venue != binding.venue
            || client.environment != binding.environment
            || client.timeout() != std::time::Duration::from_millis(timeout_ms)
        {
            return Err("driver client does not match the binding and timeout".into());
        }
        // Every request's accounting interval assumes the local clock is
        // within server_uncertainty_ms of the venue's. Measure it once before
        // any signed request, and refuse to start when it is not, or when
        // signed requests would fall outside recvWindow.
        let clock_check = if binding.venue == crate::Venue::Binance {
            let offset = client.binance_clock_offset_with(&|| probe.wall_ms())?;
            crate::rest::check_binance_clock(offset, config.server_uncertainty_ms)?;
            // upper - lower = received - sent: the measured round trip.
            let round_trip = u64::try_from(offset.1 - offset.0).map_err(|_| "round trip sign")?;
            crate::rest::check_delivery_budget(delivery_budget_ms, round_trip)?;
            Some(crate::clock_check::ClockCheck::new(
                config.clock_check_interval_ms,
                config.server_uncertainty_ms,
                Instant::now(),
            )?)
        } else {
            if config.clock_check_interval_ms == 0 {
                return Err("execution.clock_check_interval_ms must be positive".into());
            }
            None
        };
        let mut clock = Clock {
            origin,
            base_ns,
            epoch: config.clock_epoch.clone(),
        };
        let authority = if config.authority.exists() {
            Authority::open(&config.authority, maximum_bytes)?
        } else {
            Authority::create(&config.authority, config.clock_epoch.clone(), maximum_bytes)?
        };
        let term = if let Some(term) = claimed {
            let _guard = authority.guard(
                &config.owner,
                term,
                &clock.fencing_sample()?,
                config
                    .maximum_admission_ms
                    .checked_mul(1_000_000)
                    .ok_or("guard overflow")?,
            )?;
            term
        } else {
            authority
                .acquire(
                    &config.owner,
                    &clock.fencing_sample()?,
                    config
                        .lease_ms
                        .checked_mul(1_000_000)
                        .ok_or("lease overflow")?,
                )?
                .term
        };
        config.recovery.validate()?;
        Ok(Self {
            bootstrap_proof: None,
            bootstrapped: false,
            recovery: None,
            refresh: None,
            full_required: true,
            last_full_started_ns: None,
            last_commission_ns: None,
            last_rules_ns: None,
            last_light_started_ns: None,
            last_recovery_ns: 0,
            refresh_forced_for: None,
            renewal_deferred_until_ns: 0,
            backoff: RecoveryBackoff::default(),
            reads: crate::service::AsyncReads::with_capacity(RECOVERY_READS_IN_FLIGHT),
            protection: crate::service::AsyncReads::default(),
            dispatch: None,
            config,
            authority,
            term,
            credentials,
            client,
            clock,
            last_renew: Instant::now(),
            maximum_bytes,
            runlog: crate::runlog::RunLog::disabled(),
            recovery_round: None,
            clock_check,
            probe,
        })
    }
    pub fn set_runlog(&mut self, runlog: crate::runlog::RunLog) {
        self.runlog = runlog;
    }
    fn note_recovery(&mut self, engine: &Engine, reason: crate::runlog::Reason) {
        use crate::runlog::{Category, Event};
        let service = engine.state().last_service_id;
        let mut event = Event::new(Category::Recovery, reason).wal_seq(engine.state().sequence);
        if reason == crate::runlog::Reason::RecoveryStarted {
            self.recovery_round = Some((Instant::now(), service));
        } else if let Some((started, first)) = self.recovery_round.take() {
            event = event
                .value(
                    "duration_ns",
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                )
                .value("requests", service.saturating_sub(first));
        } else {
            return;
        }
        self.runlog.emit(event);
    }
    /// A recovery cycle given up on a failed or late read.
    fn note_recovery_failed(&mut self, engine: &Engine, reason: &str) {
        use crate::runlog::{Category, Event, Reason};
        let service = engine.state().last_service_id;
        let mut event = Event::new(Category::Recovery, Reason::RecoveryAbandoned)
            .wal_seq(engine.state().sequence)
            .detail(reason);
        if let Some((started, first)) = self.recovery_round.take() {
            event = event
                .value(
                    "duration_ns",
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                )
                .value("requests", service.saturating_sub(first));
        }
        self.runlog.emit(event);
    }
    fn note_renewal_lost(&self, engine: &Engine, reason: &str) {
        use crate::runlog::{Category, Event, Reason};
        self.runlog.emit(
            Event::new(Category::Gate, Reason::DeadmanRenewalLost)
                .wal_seq(engine.state().sequence)
                .detail(reason),
        );
    }
    fn note_emergency(
        &self,
        engine: &Engine,
        commands: usize,
        tier: mm_core::engine::ExitTier,
        residual: Option<&str>,
    ) {
        use crate::runlog::{Category, Event, Reason, Summary};
        let reduce = u64::from(tier == mm_core::engine::ExitTier::Reduce);
        let mut event = Event::new(Category::Emergency, Reason::EmergencyPlanPrepared)
            .wal_seq(engine.state().sequence)
            .value("commands", commands as u64)
            .value("reduce_tier", reduce);
        if let Some(residual) = residual {
            event = event.detail(residual);
        }
        self.runlog.emit(event);
        self.runlog.incident(
            Reason::EmergencyPlanPrepared,
            None,
            Summary::of(engine.state()),
        );
    }
    pub fn admit_stream(
        &mut self,
        engine: &mut Engine,
        kind: mm_core::service::Kind,
    ) -> Result<crate::broker::Ticket> {
        if !self.bootstrapped {
            return Err("request budget bootstrap not complete".into());
        }
        let io = RecoveryTransport {
            client: &self.client,
            credentials: &self.credentials,
            authority: &self.authority,
            config: &self.config,
            term: self.term,
            clock: &mut self.clock,
            maximum_bytes: self.maximum_bytes,
            exclusive_since_ms: self
                .bootstrap_proof
                .as_ref()
                .map_or(u64::MAX, |p| p.exclusive_since_ms),
            proof_hash: mm_core::joint::identity::fingerprint(&self.bootstrap_proof)?,
            reads: None,
        };
        let options = io.options()?;
        let time = options.accounting_time;
        let proof = self
            .bootstrap_proof
            .as_ref()
            .ok_or("bootstrap proof absent")?;
        engine.apply(mm_core::engine::Event::RequestExclusiveWindows {
            time,
            exclusive_since_ms: proof.exclusive_since_ms,
            proof_hash: mm_core::joint::identity::fingerprint(proof)?,
        })?;
        let now = self.clock.now_ns()?;
        let sample = self.clock.fencing_sample()?;
        let _guard = self.authority.guard(
            &self.config.owner,
            self.term,
            &sample,
            self.config
                .maximum_admission_ms
                .checked_mul(1_000_000)
                .ok_or("write bound overflow")?,
        )?;
        let id = engine
            .state()
            .last_service_id
            .checked_add(1)
            .ok_or("service id overflow")?;
        engine.apply(mm_core::engine::Event::ServiceAttempt(
            mm_core::service::Attempt {
                id,
                kind,
                request_hash: crate::hash(format!("stream:{kind:?}:{id}").as_bytes()),
                now_ns: now,
                accounting_time: time,
            },
        ))?;
        let remaining = now
            .checked_sub(self.clock.base_ns)
            .ok_or("clock regression")?;
        let expires = self
            .clock
            .origin
            .checked_add(std::time::Duration::from_nanos(remaining))
            .and_then(|t| {
                t.checked_add(std::time::Duration::from_millis(
                    self.config.maximum_admission_ms,
                ))
            })
            .ok_or("ticket expiry overflow")?;
        Ok(crate::broker::Ticket { id, expires })
    }
    pub fn finish_stream(
        &mut self,
        engine: &mut Engine,
        id: u64,
        evidence: Option<String>,
        status: Option<u16>,
        retry: Option<u64>,
    ) -> Result<()> {
        if !engine.state().services.contains_key(&id) {
            return Ok(());
        } // retired old generation
        engine.apply(mm_core::engine::Event::ServiceResult {
            id,
            evidence_hash: evidence,
        })?;
        let Some(status) = status else {
            return Ok(());
        };
        let now = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| "invalid UTC")?
                .as_millis(),
        )
        .map_err(|_| "UTC overflow")?;
        // The venue's clock is within `server_uncertainty_ms` of ours.
        let uncertainty = self.config.server_uncertainty_ms;
        if matches!(status, 418 | 429) {
            engine.apply(mm_core::engine::Event::RequestThrottled {
                upper_server_ms: now.saturating_add(uncertainty),
                retry_after_ms: retry.map(|r| r.saturating_mul(1000)),
                ban: status == 418,
            })?;
        } else if (200..300).contains(&status) {
            crate::execution::settle_throttle(engine, now.saturating_sub(uncertainty))?;
        }
        Ok(())
    }
    /// Re-measures the venue clock when due (`clock_check`), through the
    /// request budget, and books a finished measurement. Only a run whose
    /// startup measurement passed and that has not latched the clock halt
    /// lets a reconciliation clear it.
    fn check_clock(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        now: Instant,
        wall_ms: u64,
    ) -> Result<()> {
        use crate::clock_check::Outcome;
        use crate::runlog::{Category, Event, Reason};
        let Some(mut check) = self.clock_check.take() else {
            return Ok(());
        };
        let client = self.client.clone();
        let probe = self.probe.clone();
        let mut finish = |engine: &mut Engine, id, evidence, status, retry| {
            self.finish_stream(engine, id, evidence, status, retry)
        };
        let result = check.poll(engine, &mut finish).and_then(|done| match done {
            Some(outcome) => Ok(Some(outcome)),
            None => check.start(
                engine,
                now,
                wall_ms,
                |engine| {
                    self.admit_stream(engine, mm_core::service::Kind::PublicRead)
                        .map(|ticket| ticket.id)
                },
                move || {
                    client.binance_server_time_with(&|| probe.wall_ms()).map(
                        |(response, sent_ms, received_ms)| crate::clock_check::Measured {
                            response,
                            sent_ms,
                            received_ms,
                        },
                    )
                },
            ),
        });
        session.set_clear_clock_halt_on_reconcile(!check.tripped());
        self.clock_check = Some(check);
        match result? {
            Some(Outcome::Tripped(reason)) => self.runlog.emit(
                Event::new(Category::Trip, Reason::ServerClockOutOfBounds)
                    .wal_seq(engine.state().sequence)
                    .detail(&reason),
            ),
            Some(Outcome::Failed(reason)) => self.runlog.emit(
                Event::new(Category::Recovery, Reason::ServerClockCheckFailed).detail(&reason),
            ),
            Some(Outcome::Within(_)) | None => {}
        }
        Ok(())
    }
    pub fn reset_recovery(&mut self, engine: &mut Engine) -> Result<()> {
        self.note_abandoned_in_flight(engine, "recovery reset");
        self.reads.abandon(engine)?;
        self.protection.abandon(engine)?;
        self.recovery = None;
        self.refresh = None;
        self.full_required = true;
        self.last_recovery_ns = 0;
        self.invalidate_pending();
        Ok(())
    }
    /// Checks an order write that has not yet reached its socket once
    /// against the latest committed state, after a batch of ingress records
    /// was applied and made durable: health is derived from the committed
    /// facts (`Session::refresh_health`), then the write's admission checks
    /// are run again (`AsyncDispatch::recheck`). A write that still passes
    /// goes on; one that fails is revoked, nothing is sent, and its refusal
    /// (`not-sent`) reaches the kernel at the next poll, after which the
    /// model decides again. A record alone never revokes a write. Returns
    /// whether the write was revoked.
    pub fn revalidate_pending(&mut self, engine: &mut Engine, session: &Session) -> Result<bool> {
        if !self.dispatch.as_ref().is_some_and(|d| d.unsent()) {
            return Ok(false);
        }
        let now = self.clock.now_ns()?;
        if !self.protection.write_pending() {
            session.refresh_health(engine, now)?;
        }
        let Some(task) = &self.dispatch else {
            return Ok(false);
        };
        match task.recheck(engine.state(), now) {
            Ok(()) => Ok(false),
            Err(_) => {
                task.cancel_unsent();
                Ok(true)
            }
        }
    }
    pub fn invalidate_pending(&mut self) {
        if let Some(task) = &self.dispatch {
            task.cancel_unsent();
        }
    }
    pub fn begin_shutdown(&mut self, engine: &mut Engine) -> Result<()> {
        self.note_abandoned_in_flight(engine, STOP_ABANDONED);
        self.invalidate_pending();
        self.reads.abandon(engine)?;
        self.recovery = None;
        self.refresh = None;
        // A clean stop needs a full reconciliation after it began
        // (`daemon::shutdown_is_clean`): the next cycle is a full one, once,
        // without waiting for `full_spacing_ms`.
        self.full_required = true;
        self.last_full_started_ns = None;
        self.last_recovery_ns = 0;
        self.config.emergency_only = true;
        Ok(())
    }
    /// Journals the kernel-derived emergency step, if it has commands. A
    /// refused step (e.g. command capacity held by UNKNOWN intents) is left
    /// for recovery to unblock; it must not stop the service mid-exit.
    fn plan_exit(&mut self, engine: &mut Engine, now: u64) -> Result<bool> {
        let id = engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        let Some((exit, plan)) = engine.state().exit_plan(now, id)? else {
            return Ok(false);
        };
        if plan.commands.is_empty() {
            return Ok(false);
        }
        let expires_ns = now
            .checked_add(
                self.config
                    .maximum_admission_ms
                    .checked_mul(3_000_000)
                    .ok_or("emergency TTL overflow")?,
            )
            .ok_or("emergency deadline overflow")?;
        let commands = plan.commands.len();
        let tier = exit.tier;
        let residual = exit.residual_reason.clone();
        let applied = engine
            .apply(mm_core::engine::Event::SafeExit {
                exit,
                plan,
                now_ns: now,
                expires_ns,
            })
            .is_ok();
        if applied {
            self.note_emergency(engine, commands, tier, residual.as_deref());
        }
        Ok(applied)
    }
    fn safe_exit(
        &mut self,
        engine: &mut Engine,
        session: &Session,
        now: u64,
        time: TimeRange,
        timestamp: u64,
    ) -> Result<Option<crate::session::Step>> {
        let prepared = engine
            .state()
            .commands
            .keys()
            .copied()
            .find(|id| engine.state().safety_sendable(*id, now));
        if let Some(command_id) = prepared {
            let options = DispatchOptions {
                accounting_time: time,
                maximum_admission_ns: self
                    .config
                    .maximum_admission_ms
                    .checked_mul(1_000_000)
                    .ok_or("admission overflow")?,
                maximum_response_bytes: self.maximum_bytes,
                authority: &self.authority,
                owner: &self.config.owner,
                term: self.term,
                timestamp_ms: timestamp,
            };
            self.dispatch = Some(crate::execution::AsyncDispatch::start(
                engine,
                &session.binding,
                command_id,
                &self.client,
                &self.credentials,
                options,
                &mut self.clock,
                self.config.authority.clone(),
            )?);
            return Ok(Some(crate::session::Step::Progress));
        }
        // An expired unsent safety command would otherwise keep its order
        // marked pending and hide it from the next emergency step.
        if engine.state().commands.values().any(|intent| {
            matches!(
                intent.status,
                mm_core::engine::CommandStatus::Waiting | mm_core::engine::CommandStatus::Prepared
            ) && now >= intent.expires_ns
        }) {
            engine.apply(mm_core::engine::Event::ExpireUnsent { now_ns: now })?;
            return Ok(Some(crate::session::Step::Progress));
        }
        Ok(self
            .plan_exit(engine, now)?
            .then_some(crate::session::Step::Progress))
    }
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
    fn renewal_fits_health(&mut self, engine: &Engine, now: u64) -> Result<bool> {
        let admission_ns = self
            .config
            .maximum_admission_ms
            .checked_mul(1_000_000)
            .ok_or("write bound overflow")?;
        let health = engine.state().health.as_ref();
        // The kernel refuses a renewal request while its feeds are not
        // usable for risk; that is a skipped renewal, not a fatal stop.
        let feeds = engine
            .state()
            .system_health
            .as_ref()
            .is_none_or(|h| h.risk_usable(now));
        if feeds && deadman_write_fits(health, now, admission_ns)? {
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
                .wal_seq(engine.state().sequence)
                .detail("renewal skipped: health expires within maximum_admission_ms; refreshing"),
            );
        }
        Ok(false)
    }
    /// Which cycle to start now, if any. Without light refreshes: a full
    /// cycle when `due` and the backoff allows, as before. With them: a light
    /// refresh when `due` and `auto_recovery::refresh_refusal` allows one;
    /// otherwise a full cycle, once the backoff and `full_spacing_ms` allow.
    /// A full cycle that is needed but not yet allowed waits: meanwhile
    /// health is not renewed and runs out, the safe direction.
    fn next_cycle(
        &self,
        engine: &Engine,
        session: &Session,
        now: u64,
        due: bool,
    ) -> Result<Option<Cycle>> {
        let Some(light) = &self.config.recovery.light else {
            return Ok((due && self.backoff.ready(now)).then_some(Cycle::Full));
        };
        if !self.full_required
            && crate::auto_recovery::refresh_refusal(
                engine.state(),
                session,
                &self.config.recovery,
                now,
            )
            .is_ok()
        {
            // At most one per `refresh_ms` (the request budget is sized on
            // it), whatever cleared health in between.
            let refresh = self
                .config
                .recovery
                .refresh_ms
                .checked_mul(1_000_000)
                .ok_or("refresh interval overflow")?;
            let spaced = self
                .last_light_started_ns
                .is_none_or(|started| now.saturating_sub(started) >= refresh);
            return Ok((due && spaced).then_some(Cycle::Light));
        }
        let spacing = light
            .full_spacing_ms
            .checked_mul(1_000_000)
            .ok_or("full spacing overflow")?;
        let spaced = self
            .last_full_started_ns
            .is_none_or(|started| now.saturating_sub(started) >= spacing);
        Ok((spaced && self.backoff.ready(now)).then_some(Cycle::Full))
    }
    /// Whether the next full cycle reads the commission rate: always without
    /// light refreshes; with them, when no full cycle of this run proved it
    /// within `commission_refresh_ms`.
    fn commission_due(&self, now: u64) -> Result<bool> {
        self.proof_due(self.last_commission_ns, now)
    }
    /// The instrument rules are re-read on the commission's schedule; every
    /// full cycle reads them when light refreshes are not configured.
    fn rules_due(&self, now: u64) -> Result<bool> {
        self.proof_due(self.last_rules_ns, now)
    }
    fn proof_due(&self, last: Option<u64>, now: u64) -> Result<bool> {
        let Some(light) = &self.config.recovery.light else {
            return Ok(true);
        };
        let period = light
            .commission_refresh_ms
            .checked_mul(1_000_000)
            .ok_or("commission refresh overflow")?;
        Ok(last.is_none_or(|at| now.saturating_sub(at) >= period))
    }
    /// The cycle in flight, if any, is given up (`detail` says why): its
    /// runlog record, marked `light` for a light refresh.
    fn note_abandoned_in_flight(&mut self, engine: &Engine, detail: &str) {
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
    /// A light refresh's runlog record: the recovery reasons, marked
    /// `light` = 1.
    fn note_refresh(
        &mut self,
        engine: &Engine,
        reason: crate::runlog::Reason,
        detail: Option<&str>,
    ) {
        use crate::runlog::{Category, Event};
        let service = engine.state().last_service_id;
        let mut event = Event::new(Category::Recovery, reason)
            .wal_seq(engine.state().sequence)
            .value("light", 1u64);
        if reason == crate::runlog::Reason::RecoveryStarted {
            self.recovery_round = Some((Instant::now(), service));
        } else if let Some((started, first)) = self.recovery_round.take() {
            event = event
                .value(
                    "duration_ns",
                    u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                )
                .value("requests", service.saturating_sub(first));
        }
        if let Some(detail) = detail {
            event = event.detail(detail);
        }
        self.runlog.emit(event);
    }
    pub fn mutation_inflight(&self) -> bool {
        self.dispatch.is_some() || self.protection.write_pending()
    }
    pub fn bootstrapped(&self) -> bool {
        self.bootstrapped
    }
    pub fn quiescent(&self) -> bool {
        self.dispatch.is_none() && !self.protection.write_pending()
    }
    pub fn tick(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
    ) -> Result<crate::session::Step> {
        self.tick_with_ingress(engine, session, true)
    }
    pub fn tick_with_ingress(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        allow_new_risk: bool,
    ) -> Result<crate::session::Step> {
        if self.dispatch.is_none()
            && !self.protection.write_pending()
            && self.last_renew.elapsed().as_millis() >= u128::from(self.config.lease_ms / 3)
        {
            self.authority.renew(
                &self.config.owner,
                self.term,
                &self.clock.fencing_sample()?,
                self.config
                    .lease_ms
                    .checked_mul(1000000)
                    .ok_or("lease overflow")?,
            )?;
            self.last_renew = Instant::now();
        }
        if let Some(task) = &mut self.dispatch {
            if let Some(outcome) = task.poll(engine)? {
                self.dispatch = None;
                return Ok(crate::session::Step::Sent(outcome));
            }
            return Ok(crate::session::Step::Progress);
        }
        let timestamp = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| "invalid server clock")?
                .as_millis(),
        )
        .map_err(|_| "server time overflow")?;
        let lower = timestamp
            .checked_sub(self.config.server_uncertainty_ms)
            .ok_or("server interval underflow")?;
        let upper = timestamp
            .checked_add(self.config.server_uncertainty_ms)
            .and_then(|t| t.checked_add(self.config.maximum_admission_ms))
            .ok_or("server interval overflow")?;
        let time = TimeRange {
            lower_ms: lower,
            upper_ms: upper,
        };
        if self.bootstrap_proof.is_none() {
            let proof = crate::bootstrap::prepare(engine, &self.config.bootstrap, time)?;
            crate::bootstrap::commit(engine, &proof)?;
            self.bootstrap_proof = Some(proof);
        }
        if !crate::bootstrap::ready(
            self.bootstrap_proof.as_ref().ok_or("bootstrap missing")?,
            time,
        ) {
            return Ok(crate::session::Step::NeedsEvidence(
                mm_core::engine::Work::WaitUntil {
                    at_ns: self
                        .clock
                        .now_ns()?
                        .checked_add(100_000_000)
                        .ok_or("clock overflow")?,
                },
            ));
        }
        self.bootstrapped = true;
        let proof = self
            .bootstrap_proof
            .as_ref()
            .ok_or("bootstrap proof absent")?;
        let budget = &engine.state().requests.budget;
        let mut next_budget = budget.clone();
        next_budget.open_exclusive_windows(time, proof.exclusive_since_ms)?;
        if mm_core::joint::identity::fingerprint(&next_budget.usage)?
            != mm_core::joint::identity::fingerprint(&budget.usage)?
            || next_budget.ready != budget.ready
        {
            engine.apply(mm_core::engine::Event::RequestExclusiveWindows {
                time,
                exclusive_since_ms: proof.exclusive_since_ms,
                proof_hash: mm_core::joint::identity::fingerprint(proof)?,
            })?;
        }
        if time.lower_ms < engine.state().requests.budget.blocked_until_ms {
            return Ok(crate::session::Step::NeedsEvidence(
                mm_core::engine::Work::WaitUntil {
                    at_ns: self
                        .clock
                        .now_ns()?
                        .checked_add(100_000_000)
                        .ok_or("clock overflow")?,
                },
            ));
        }
        self.check_clock(engine, session, Instant::now(), timestamp)?;
        let mut next_budget = engine.state().requests.budget.clone();
        next_budget.retire_completed(time)?;
        next_budget.retire_service_windows(time)?;
        if next_budget.reservations.len() != engine.state().requests.budget.reservations.len() {
            engine.apply(mm_core::engine::Event::RetireRequests { time })?;
        }
        let now = self.clock.now_ns()?;
        let expired: Vec<_> = engine
            .state()
            .commands
            .iter()
            .filter(|(_, i)| {
                i.status == mm_core::engine::CommandStatus::Attempted && now >= i.expires_ns
            })
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            engine.apply(mm_core::engine::Event::Timeout { command_id: id })?;
        }
        // Protection has its own one-slot worker and never waits for a slow
        // recovery read. Completion is committed only by this writer.
        let next_id = engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        // Feed health is derived from committed facts when a frame is
        // applied; a recovery committed between frames leaves it describing
        // the account before it. Derive it now, so the scheduler and the
        // kernel's own checks judge the same health.
        if !self.protection.write_pending() {
            session.refresh_health(engine, now)?;
        }
        let renew = self.protection.write_pending()
            || (now >= self.renewal_deferred_until_ns
                && matches!(
                    engine.next_work(now, next_id)?,
                    mm_core::engine::Work::RenewDeadman
                )
                && self.renewal_fits_health(engine, now)?);
        if renew {
            let countdown = engine.state().config.safety_policy.countdown_ms;
            let wire = crate::service::deadman_request(&session.binding, countdown)?;
            let proof = crate::service::WriteAuthority {
                path: self.config.authority.clone(),
                owner: self.config.owner.clone(),
                term: self.term,
                maximum_bytes: self.maximum_bytes,
                clock: self.clock.clone(),
            };
            let options = DispatchOptions {
                accounting_time: time,
                maximum_admission_ns: self
                    .config
                    .maximum_admission_ms
                    .checked_mul(1_000_000)
                    .ok_or("admission overflow")?,
                maximum_response_bytes: self.maximum_bytes,
                authority: &self.authority,
                owner: &self.config.owner,
                term: self.term,
                timestamp_ms: timestamp,
            };
            let before = self.protection.completed_id();
            match self.protection.poll(
                engine,
                &session.binding,
                &wire,
                true,
                &self.client,
                &self.credentials,
                options,
                &mut self.clock,
                Some(proof),
            ) {
                Ok(response) => {
                    if let Err(reason) = crate::service::validate_deadman_response(
                        &session.binding,
                        countdown,
                        &response,
                    ) {
                        engine.apply(mm_core::engine::Event::ServiceResult {
                            id: self.protection.completed_id().ok_or("deadman id missing")?,
                            evidence_hash: None,
                        })?;
                        return Err(reason);
                    }
                    // No other mutation can run while protection is in flight;
                    // its service id is retained independently of read work.
                    let id = self.protection.completed_id().ok_or("deadman id missing")?;
                    let renewed = engine.apply(mm_core::engine::Event::ServiceRenewed {
                        id,
                        now_ns: self.clock.now_ns()?,
                        countdown_ms: countdown,
                        evidence_hash: crate::hash(&response.body),
                    });
                    if let Err(reason) = renewed {
                        // A matching receipt that came back after its
                        // delivery budget is not a confirmation: lost.
                        engine.apply(mm_core::engine::Event::ServiceResult {
                            id,
                            evidence_hash: None,
                        })?;
                        self.note_renewal_lost(engine, &reason);
                    }
                }
                Err(reason) if reason == crate::service::READ_PENDING => {}
                Err(reason) if budget_refused(&reason) => {
                    // The request budget had no room: nothing was recorded or
                    // sent (`Engine::apply` is atomic). A skipped renewal, the
                    // safe direction, retried after a short pause.
                    self.renewal_deferred_until_ns = now
                        .checked_add(RENEWAL_RETRY_NS)
                        .ok_or("renewal retry overflow")?;
                    self.note_renewal_lost(engine, &reason);
                }
                Err(reason) => {
                    if !renewal_lost(engine, before, self.protection.completed_id()) {
                        return Err(reason);
                    }
                    self.note_renewal_lost(engine, &reason);
                }
            }
            return Ok(crate::session::Step::Progress);
        }
        // Safe exit outranks recovery: a prepared cancel/reduce is sent, and
        // the kernel's next emergency step is journaled, before account reads.
        if let Some(step) = self.safe_exit(engine, session, now, time, timestamp)? {
            return Ok(step);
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
                || now.saturating_sub(self.last_recovery_ns) >= interval;
            if self.recovery.is_none() && self.refresh.is_none() {
                match self.next_cycle(engine, session, now, due)? {
                    Some(Cycle::Full) => {
                        let mut recovery = crate::auto_recovery::Recovery::new(
                            session.binding.clone(),
                            self.config.recovery.clone(),
                            now,
                            timestamp,
                        )?;
                        if !self.commission_due(now)? {
                            recovery = recovery.without_commission();
                        }
                        if !self.rules_due(now)? {
                            recovery = recovery.without_rules();
                        }
                        self.recovery = Some(recovery);
                        self.last_full_started_ns = Some(now);
                        self.note_recovery(engine, crate::runlog::Reason::RecoveryStarted);
                    }
                    Some(Cycle::Light) => {
                        self.refresh = Some(crate::auto_recovery::Refresh::new(
                            &session.binding,
                            self.config.recovery.clone(),
                            now,
                        )?);
                        self.last_light_started_ns = Some(now);
                        self.note_refresh(engine, crate::runlog::Reason::RecoveryStarted, None);
                    }
                    None => {}
                }
            }
            if self.recovery.is_some() || self.refresh.is_some() {
                let strategy = if self.config.emergency_only {
                    Some(
                        now.checked_add(
                            self.config
                                .recovery
                                .health_ttl_ms
                                .checked_mul(1_000_000)
                                .ok_or("strategy TTL overflow")?,
                        )
                        .ok_or("strategy TTL overflow")?,
                    )
                } else {
                    engine.state().continuous.as_ref().map(|a| a.expires_ns)
                };
                let mut io = RecoveryTransport {
                    client: &self.client,
                    credentials: &self.credentials,
                    authority: &self.authority,
                    config: &self.config,
                    term: self.term,
                    clock: &mut self.clock,
                    maximum_bytes: self.maximum_bytes,
                    exclusive_since_ms: self
                        .bootstrap_proof
                        .as_ref()
                        .ok_or("bootstrap proof absent")?
                        .exclusive_since_ms,
                    proof_hash: mm_core::joint::identity::fingerprint(&self.bootstrap_proof)?,
                    reads: Some(&mut self.reads),
                };
                if let Some(mut refresh) = self.refresh.take() {
                    let progress = match refresh.step(engine, session, &mut io, strategy) {
                        Ok(progress) => progress,
                        Err(reason)
                            if reason == crate::service::READ_PENDING
                                || budget_refused(&reason) =>
                        {
                            self.refresh = Some(refresh);
                            return Ok(crate::session::Step::NeedsEvidence(
                                mm_core::engine::Work::Reconcile,
                            ));
                        }
                        Err(reason) if recovery_cycle_failed(&reason) => {
                            // Nothing was renewed; a full cycle is next.
                            self.reads.abandon(engine)?;
                            self.full_required = true;
                            self.last_recovery_ns = 0;
                            self.note_refresh(
                                engine,
                                crate::runlog::Reason::RecoveryAbandoned,
                                Some(&reason),
                            );
                            return Ok(crate::session::Step::Progress);
                        }
                        Err(reason) => return Err(reason),
                    };
                    match progress {
                        crate::auto_recovery::RefreshProgress::Pending => {
                            self.refresh = Some(refresh)
                        }
                        crate::auto_recovery::RefreshProgress::Renewed => {
                            self.last_recovery_ns = now;
                            self.note_refresh(
                                engine,
                                crate::runlog::Reason::RecoveryCompleted,
                                None,
                            );
                        }
                        crate::auto_recovery::RefreshProgress::Escalate(reason) => {
                            self.full_required = true;
                            self.last_recovery_ns = 0;
                            self.note_refresh(
                                engine,
                                crate::runlog::Reason::RecoveryAccountChanged,
                                Some(&reason),
                            );
                        }
                    }
                    return Ok(crate::session::Step::Progress);
                }
                let mut recovery = self.recovery.take().ok_or("recovery absent")?;
                let progress = match recovery.step(engine, session, &mut io, strategy) {
                    Ok(progress) => progress,
                    Err(reason)
                        if reason == crate::service::READ_PENDING || budget_refused(&reason) =>
                    {
                        self.recovery = Some(recovery);
                        return Ok(crate::session::Step::NeedsEvidence(
                            mm_core::engine::Work::Reconcile,
                        ));
                    }
                    Err(reason) if recovery_cycle_failed(&reason) => {
                        // The cycle's reads are incomplete: nothing of it was
                        // committed and the account stays as locked as it
                        // was. A read still in flight is abandoned (its
                        // attempt stays unresolved). Retried after the same
                        // growing delay as an account change, and bounded
                        // by the same halt; a fatal stop here would leave
                        // resting orders to the venue countdown.
                        self.reads.abandon(engine)?;
                        self.last_recovery_ns = 0;
                        self.full_required = true;
                        let limit = self.backoff.changed(now, self.config.recovery.refresh_ms)?;
                        self.note_recovery_failed(engine, &reason);
                        if limit && !engine.state().halted.contains(RECOVERY_NOT_CONVERGING_HALT) {
                            engine.apply(mm_core::engine::Event::Trip {
                                reason: RECOVERY_NOT_CONVERGING_HALT.into(),
                            })?;
                        }
                        return Ok(crate::session::Step::Progress);
                    }
                    Err(reason) => return Err(reason),
                };
                match progress {
                    crate::auto_recovery::Progress::Pending => self.recovery = Some(recovery),
                    crate::auto_recovery::Progress::Recovered => {
                        self.last_recovery_ns = now;
                        self.backoff.recovered();
                        self.full_required = false;
                        if recovery.reads_commission() {
                            self.last_commission_ns = Some(now);
                        }
                        if recovery.reads_rules() {
                            self.last_rules_ns = Some(now);
                        }
                        self.note_recovery(engine, crate::runlog::Reason::RecoveryCompleted);
                    }
                    crate::auto_recovery::Progress::AccountChanged => {
                        // Retried after a growing delay, not at once: a
                        // difference that persists (e.g. an order the venue
                        // closed without a record recovery can read) would
                        // otherwise rerun every cycle without pause.
                        self.last_recovery_ns = 0;
                        self.full_required = true;
                        let limit = self.backoff.changed(now, self.config.recovery.refresh_ms)?;
                        self.note_recovery(engine, crate::runlog::Reason::RecoveryAccountChanged);
                        if limit && !engine.state().halted.contains(RECOVERY_NOT_CONVERGING_HALT) {
                            engine.apply(mm_core::engine::Event::Trip {
                                reason: RECOVERY_NOT_CONVERGING_HALT.into(),
                            })?;
                        }
                    }
                }
                return Ok(crate::session::Step::Progress);
            }
        }
        if self.config.emergency_only {
            watchdog_may_hold(engine)?;
        }
        let safety_command = engine
            .state()
            .commands
            .keys()
            .copied()
            .find(|id| engine.state().safety_sendable(*id, now));
        let id = engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        let work = safety_command.map_or_else(
            || engine.next_work(now, id),
            |command_id| Ok(mm_core::engine::Work::Submit { command_id }),
        )?;
        match work {
            mm_core::engine::Work::Submit { command_id } => {
                if !allow_new_risk
                    && engine.state().commands.get(&command_id).is_some_and(|i| {
                        matches!(
                            i.command.action,
                            mm_core::joint::control::Action::Post { .. }
                                | mm_core::joint::control::Action::Amend { .. }
                        )
                    })
                {
                    return Ok(crate::session::Step::NeedsEvidence(
                        mm_core::engine::Work::WaitUntil { at_ns: now },
                    ));
                }
                let options = DispatchOptions {
                    accounting_time: time,
                    maximum_admission_ns: self
                        .config
                        .maximum_admission_ms
                        .checked_mul(1_000_000)
                        .ok_or("admission overflow")?,
                    maximum_response_bytes: self.maximum_bytes,
                    authority: &self.authority,
                    owner: &self.config.owner,
                    term: self.term,
                    timestamp_ms: timestamp,
                };
                match crate::execution::AsyncDispatch::start(
                    engine,
                    &session.binding,
                    command_id,
                    &self.client,
                    &self.credentials,
                    options,
                    &mut self.clock,
                    self.config.authority.clone(),
                ) {
                    Ok(dispatch) => self.dispatch = Some(dispatch),
                    Err(reason) => {
                        return defer_uncovered_write(reason).map(|wait| {
                            // Nothing was admitted or sent. The account
                            // health a quote rests on is about to expire:
                            // refresh it now rather than wait out the
                            // interval, then the quote may go.
                            self.last_recovery_ns = 0;
                            crate::session::Step::NeedsEvidence(mm_core::engine::Work::WaitUntil {
                                at_ns: now.saturating_add(wait),
                            })
                        });
                    }
                }
                Ok(crate::session::Step::Progress)
            }
            mm_core::engine::Work::ExpireUnsent { at_ns } => {
                engine.apply(mm_core::engine::Event::ExpireUnsent { now_ns: at_ns })?;
                Ok(crate::session::Step::Progress)
            }
            // The restricted experiment's rule (`mm_core::experiment`): the
            // kernel derives the plan and re-derives it when it is applied;
            // its commands then wait for `Submit` like any other. Never in
            // a watchdog or a stopping service, nor while new risk is held.
            mm_core::engine::Work::DecideExperiment { .. }
                if self.config.emergency_only || !allow_new_risk =>
            {
                Ok(crate::session::Step::NeedsEvidence(
                    mm_core::engine::Work::WaitUntil { at_ns: now },
                ))
            }
            mm_core::engine::Work::DecideExperiment { .. } => {
                if let Some(plan) = engine.state().experiment_plan(now)? {
                    engine
                        .apply(mm_core::engine::Event::ExperimentDecision { plan, now_ns: now })?;
                }
                Ok(crate::session::Step::Progress)
            }
            // A prepared quote the fee gate no longer admits is withdrawn,
            // never sent.
            mm_core::engine::Work::Withdraw { command_id } => {
                engine.apply(mm_core::engine::Event::WithdrawUnsent {
                    command_id,
                    now_ns: now,
                })?;
                Ok(crate::session::Step::Progress)
            }
            mm_core::engine::Work::Emergency { plan, .. } if !plan.commands.is_empty() => {
                self.plan_exit(engine, now)?;
                Ok(crate::session::Step::Progress)
            }
            mm_core::engine::Work::FinishSession => {
                engine.apply(mm_core::engine::Event::CompleteSession)?;
                Ok(crate::session::Step::Progress)
            }
            other => Ok(crate::session::Step::NeedsEvidence(other)),
        }
    }
}

/// A watchdog, or a service whose stop has begun (`begin_shutdown`), never
/// submits a quote. A quote the kernel prepared but never attempted
/// (`Prepared`: `take_command` journals `Attempted` before any send) is not
/// a failure while the kernel is halted: `Engine::next_work` never submits
/// under a halt; under the stop's `SHUTDOWN_HALT` it withdraws the quote
/// unsent at once (`Work::Withdraw`), under another halt the intent is
/// released at its expiry (`Work::ExpireUnsent`). Only a prepared quote the
/// kernel could still submit (no halt) is refused.
///
/// Seen in `e2e_binance_resting_bid_is_cancelled_unverified_live`: the kernel
/// decided a new bid when the account refresh cleared, a few milliseconds
/// before the test requested the stop; the stop's halt and the
/// emergency-only switch found that bid prepared, and the service exited
/// with `halt_driver_failure` (before this check) or, held until its
/// expiry, did not settle flat within the stop bound (before the
/// withdrawal).
pub(crate) fn watchdog_may_hold(engine: &Engine) -> Result<()> {
    let prepared_quote = engine.state().commands.values().any(|i| {
        i.status == mm_core::engine::CommandStatus::Prepared
            && matches!(
                i.command.action,
                mm_core::joint::control::Action::Post { .. }
                    | mm_core::joint::control::Action::Amend { .. }
            )
    });
    if prepared_quote && engine.state().halted.is_empty() {
        return Err("watchdog cannot submit risk-increasing commands".into());
    }
    Ok(())
}
/// A quote write `AsyncDispatch::start` refused because it could not
/// complete before its intent or account health deadlines
/// (`execution::WRITE_NOT_COVERED`) is deferred, not a fatal stop: nothing
/// was admitted or sent, which is the safe direction. Returns the pause
/// before the scheduler is asked again; any other refusal stays an error.
pub(crate) fn defer_uncovered_write(reason: String) -> Result<u64> {
    if reason == crate::execution::WRITE_NOT_COVERED {
        Ok(WRITE_DEFER_NS)
    } else {
        Err(reason)
    }
}
/// Independent recovery reads in flight at once (`AsyncReads`); each is
/// still admitted by the request budget on its own.
pub(crate) const RECOVERY_READS_IN_FLIGHT: usize = 4;
/// Pause before a quote write that did not fit its deadlines is retried.
const WRITE_DEFER_NS: u64 = 10_000_000;
/// Pause before a renewal the request budget refused is tried again.
const RENEWAL_RETRY_NS: u64 = 100_000_000;
/// The request budget refused a request before anything was recorded:
/// shared capacity or tokens exhausted, a throttle cooldown, a counter
/// update past the capacity.
pub(crate) fn budget_refused(reason: &str) -> bool {
    matches!(
        reason,
        "shared venue request capacity exceeded"
            | "shared venue token capacity exceeded"
            | "venue throttle/ban cooldown active"
            | "updated counter exceeds remaining capacity"
    )
}

/// Whether a recovery step failed on its transport or its time bound, not
/// on what it read: a read answered with a non-2xx status or cut short
/// (`service::QUERY_REJECTED`), a transport failure, a lost read worker,
/// or a cycle past `maximum_cycle_ms`. Such a cycle is retried; anything
/// else (lost authority, a compliance halt, evidence that contradicts the
/// kernel) stays fatal.
pub(crate) fn recovery_cycle_failed(reason: &str) -> bool {
    matches!(
        reason,
        crate::service::QUERY_REJECTED
            | "REST transport failed; mutation outcome unknown"
            | "recovery read worker lost"
            | "recovery cycle exceeded declared time bound"
    )
}

/// Detail of the `recovery_abandoned` record of a cycle the stop gave up.
pub const STOP_ABANDONED: &str = "service stopping";
/// The kind of recovery cycle `Driver::next_cycle` starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cycle {
    Full,
    Light,
}
/// Halt latched once `MAXIMUM_UNCONVERGED_CYCLES` recovery cycles in a row
/// ended in `AccountChanged`: the account could not be verified for that
/// long. Like any halt it stops new risk and the kernel's exit cancels
/// resting orders; recovery keeps retrying at the capped delay, and the
/// first clean reconciliation clears it (`Session::reconcile_clears`).
pub const RECOVERY_NOT_CONVERGING_HALT: &str = "recovery_not_converging";
/// Consecutive `AccountChanged` cycles before `RECOVERY_NOT_CONVERGING_HALT`.
/// With the delay doubling from `refresh_ms` this is about 255 refresh
/// periods (about 100 s at 400 ms) without one clean reconciliation.
pub const MAXIMUM_UNCONVERGED_CYCLES: u32 = 8;
/// Longest delay between two recovery cycles after `AccountChanged`.
pub const MAXIMUM_RECOVERY_BACKOFF_MS: u64 = 60_000;
/// Delay before the next recovery cycle after cycles that ended in
/// `AccountChanged`: `refresh_ms`, doubled per further consecutive one, at
/// most `MAXIMUM_RECOVERY_BACKOFF_MS`. A recovered cycle resets it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct RecoveryBackoff {
    consecutive: u32,
    not_before_ns: u64,
}
impl RecoveryBackoff {
    pub(crate) fn ready(&self, now_ns: u64) -> bool {
        now_ns >= self.not_before_ns
    }
    pub(crate) fn recovered(&mut self) {
        *self = Self::default();
    }
    /// Records one more `AccountChanged` at `now_ns`; true once the count
    /// reaches `MAXIMUM_UNCONVERGED_CYCLES`.
    pub(crate) fn changed(&mut self, now_ns: u64, refresh_ms: u64) -> Result<bool> {
        self.consecutive = self.consecutive.saturating_add(1);
        let doublings = self.consecutive.saturating_sub(1).min(32);
        let delay_ms = refresh_ms
            .saturating_mul(1u64 << doublings)
            .min(MAXIMUM_RECOVERY_BACKOFF_MS);
        self.not_before_ns = now_ns
            .checked_add(delay_ms.checked_mul(1_000_000).ok_or("backoff overflow")?)
            .ok_or("backoff overflow")?;
        Ok(self.consecutive >= MAXIMUM_UNCONVERGED_CYCLES)
    }
}

/// Whether a deadman write admitted at `now_ns` and bounded by
/// `maximum_admission_ns` ends before every deadline of `health`: account,
/// public and private transport, strategy. No health: it does not.
pub(crate) fn deadman_write_fits(
    health: Option<&mm_core::engine::AccountHealth>,
    now_ns: u64,
    maximum_admission_ns: u64,
) -> Result<bool> {
    let deadline = now_ns
        .checked_add(maximum_admission_ns)
        .ok_or("write deadline overflow")?;
    Ok(health.is_some_and(|h| {
        [
            h.valid_until_ns,
            h.public_valid_until_ns,
            h.private_valid_until_ns,
            h.strategy_valid_until_ns,
            h.transport_valid_until_ns,
        ]
        .iter()
        .all(|t| deadline < *t)
    }))
}

/// A deadman renewal that completed in this poll (`after` differs from
/// `before`) and was recorded as unknown: sent, or possibly sent, without
/// a confirmation (transport error, timeout, non-2xx, late receipt). The
/// kernel retries it on its renewal interval, which is sized to absorb
/// `mm_core::safety::RENEWALS_MAY_BE_LOST` of them; quotes stop being sent
/// once the last confirmed countdown nears its end. Anything else (lost
/// authority, a receipt for another countdown or scope) stays fatal.
pub(crate) fn renewal_lost(engine: &Engine, before: Option<u64>, after: Option<u64>) -> bool {
    after.is_some_and(|id| {
        Some(id) != before
            && engine
                .state()
                .services
                .get(&id)
                .is_some_and(|r| r.unknown && r.deadman_generation.is_some())
    })
}

struct RecoveryTransport<'a> {
    exclusive_since_ms: u64,
    proof_hash: String,
    client: &'a Client,
    credentials: &'a Credentials,
    authority: &'a Authority,
    config: &'a Config,
    term: u64,
    clock: &'a mut Clock,
    maximum_bytes: usize,
    reads: Option<&'a mut crate::service::AsyncReads>,
}
impl RecoveryTransport<'_> {
    fn options(&self) -> Result<DispatchOptions<'_>> {
        let timestamp = u64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| "invalid UTC time")?
                .as_millis(),
        )
        .map_err(|_| "UTC overflow")?;
        Ok(DispatchOptions {
            accounting_time: TimeRange {
                lower_ms: timestamp
                    .checked_sub(self.config.server_uncertainty_ms)
                    .ok_or("time underflow")?,
                upper_ms: timestamp
                    .checked_add(self.config.server_uncertainty_ms)
                    .and_then(|n| n.checked_add(self.config.maximum_admission_ms))
                    .ok_or("time overflow")?,
            },
            maximum_admission_ns: self
                .config
                .maximum_admission_ms
                .checked_mul(1_000_000)
                .ok_or("admission overflow")?,
            maximum_response_bytes: self.maximum_bytes,
            authority: self.authority,
            owner: &self.config.owner,
            term: self.term,
            timestamp_ms: timestamp,
        })
    }
}
impl crate::auto_recovery::Io for RecoveryTransport<'_> {
    fn now_ns(&mut self) -> Result<u64> {
        self.clock.now_ns()
    }
    fn launch(&mut self, engine: &mut Engine) -> Result<()> {
        self.reads
            .as_mut()
            .map_or(Ok(()), |reads| reads.launch(engine))
    }
    fn query(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        query: crate::rest::Query,
        client_id: Option<&str>,
    ) -> Result<crate::rest::Response> {
        let options = self.options()?;
        let (wire, private) =
            self.client
                .query_wire(query, &binding.contract.identity.instrument, client_id)?;
        if self
            .reads
            .as_ref()
            .map_or(Ok(true), |reads| reads.needs_admission(&wire))?
        {
            engine.apply(mm_core::engine::Event::RequestExclusiveWindows {
                time: options.accounting_time,
                exclusive_since_ms: self.exclusive_since_ms,
                proof_hash: self.proof_hash.clone(),
            })?;
        }
        // Options borrow only immutable fields; the clock is an independent field.
        let options = DispatchOptions {
            accounting_time: options.accounting_time,
            maximum_admission_ns: options.maximum_admission_ns,
            maximum_response_bytes: options.maximum_response_bytes,
            authority: self.authority,
            owner: &self.config.owner,
            term: self.term,
            timestamp_ms: options.timestamp_ms,
        };
        self.reads.as_mut().ok_or("async reader absent")?.poll(
            engine,
            binding,
            &wire,
            private,
            self.client,
            self.credentials,
            options,
            self.clock,
            None,
        )
    }
    fn page(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        pager: &mut crate::history::Pager,
    ) -> Result<Vec<serde_json::Value>> {
        let options = self.options()?;
        let wire = pager.request()?;
        if self
            .reads
            .as_ref()
            .map_or(Ok(true), |reads| reads.needs_admission(&wire))?
        {
            engine.apply(mm_core::engine::Event::RequestExclusiveWindows {
                time: options.accounting_time,
                exclusive_since_ms: self.exclusive_since_ms,
                proof_hash: self.proof_hash.clone(),
            })?;
        }
        let options = DispatchOptions {
            accounting_time: options.accounting_time,
            maximum_admission_ns: options.maximum_admission_ns,
            maximum_response_bytes: options.maximum_response_bytes,
            authority: self.authority,
            owner: &self.config.owner,
            term: self.term,
            timestamp_ms: options.timestamp_ms,
        };
        let response = self.reads.as_mut().ok_or("async reader absent")?.poll(
            engine,
            binding,
            &wire,
            true,
            self.client,
            self.credentials,
            options,
            self.clock,
            None,
        )?;
        let mut next = pager.clone();
        let rows = next.accept(&response)?;
        *pager = next;
        Ok(rows)
    }
}

fn recovery_book_usable(state: &mm_core::engine::State, now: u64) -> bool {
    state.book.invalid.is_none()
        && state
            .system_health
            .as_ref()
            .is_some_and(|h| h.book.is_usable(now))
}
/// Refuses to start while a recorded rate-limit cooldown may still hold.
/// The cooldown is in venue server time; the local wall clock is trusted to
/// `uncertainty_ms` of it, so the cooldown counts as ended only once it has
/// passed even for a server that far behind. Startup sends requests outside
/// the request budget (the Binance server-time query), so this is checked
/// before any of them: requests during a ban lengthen it.
pub(crate) fn refuse_while_cooling_down(
    blocked_until_server_ms: u64,
    wall_ms: u64,
    uncertainty_ms: u64,
) -> Result<()> {
    if blocked_until_server_ms.saturating_add(uncertainty_ms) >= wall_ms
        && blocked_until_server_ms > 0
    {
        return Err(format!(
            "a rate-limit cooldown is recorded until server time {blocked_until_server_ms} ms; \
             no request is sent before it ends. Once the venue limit is known to be lifted, an \
             operator may release it offline: clear-request-cooldown --config <config> \
             --blocked-until-ms {blocked_until_server_ms} --note <text>"
        ));
    }
    Ok(())
}
#[cfg(test)]
mod readiness_tests {
    #[test]
    fn explicit_missing_expired_or_invalid_feed_cannot_use_old_valid_book() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        let config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let mut state = mm_core::engine::State::new(config).unwrap();
        state.book.invalid = None;
        assert!(!super::recovery_book_usable(&state, 10));
        let mut health = mm_core::health::SystemHealth::default();
        health.book = mm_core::health::FeedHealth::invalid("gap");
        state.system_health = Some(health.clone());
        assert!(!super::recovery_book_usable(&state, 10));
        health.book = mm_core::health::FeedHealth {
            status: mm_core::health::FeedStatus::Healthy,
            reason: None,
            last_receive_ns: Some(1),
            valid_until_ns: Some(20),
        };
        state.system_health = Some(health);
        assert!(super::recovery_book_usable(&state, 10));
        assert!(!super::recovery_book_usable(&state, 20));
        state.book.invalid = Some("canonical gap".into());
        assert!(!super::recovery_book_usable(&state, 10));
    }
}
#[cfg(test)]
mod startup_cooldown_tests {
    /// A persisted rate-limit cooldown forbids every request, including the
    /// unsigned server-time query sent before the driver takes authority.
    #[test]
    fn no_startup_request_while_a_cooldown_may_still_hold() {
        use super::refuse_while_cooling_down as refuse;
        let wall = 1_700_000_000_000u64;
        // No cooldown ever recorded.
        refuse(0, wall, 500).unwrap();
        // Ended, even if the server clock is 500 ms behind ours.
        refuse(wall - 501, wall, 500).unwrap();
        // Possibly still in force once the clock bound is allowed for.
        assert!(refuse(wall - 500, wall, 500).is_err());
        assert!(refuse(wall + 60_000, wall, 500).is_err());
        // Without Retry-After the cooldown has no end.
        assert!(refuse(u64::MAX, wall, 500).is_err());
    }
}
#[cfg(test)]
mod backoff_tests {
    use super::{MAXIMUM_RECOVERY_BACKOFF_MS, MAXIMUM_UNCONVERGED_CYCLES, RecoveryBackoff};
    const MS: u64 = 1_000_000;

    /// Audit 2026-11-11 (P3): an `AccountChanged` cycle reset the recovery
    /// clock and the next tick started another at once, for ever. Injected
    /// times; no venue.
    #[test]
    fn persistent_account_changes_back_off_and_reach_a_bounded_halt() {
        let mut backoff = RecoveryBackoff::default();
        assert!(backoff.ready(0));
        let mut now = 1_000 * MS;
        let mut delays = vec![];
        for cycle in 1..=MAXIMUM_UNCONVERGED_CYCLES + 3 {
            let limit = backoff.changed(now, 400).unwrap();
            assert_eq!(limit, cycle >= MAXIMUM_UNCONVERGED_CYCLES, "cycle {cycle}");
            let mut wait = 0;
            while !backoff.ready(now + wait) {
                wait += MS;
            }
            delays.push(wait / MS);
            now += wait;
        }
        assert_eq!(
            &delays[..9],
            &[
                400, 800, 1_600, 3_200, 6_400, 12_800, 25_600, 51_200, 60_000
            ]
        );
        assert!(delays.iter().all(|d| *d <= MAXIMUM_RECOVERY_BACKOFF_MS));
        backoff.recovered();
        assert!(backoff.ready(now));
        assert!(!backoff.changed(now, 400).unwrap());
        assert!(!backoff.ready(now + 399 * MS));
        assert!(backoff.ready(now + 400 * MS));
    }
}
#[cfg(test)]
mod link_tests;
