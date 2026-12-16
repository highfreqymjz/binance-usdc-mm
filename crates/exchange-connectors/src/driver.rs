//! Single-owner scheduler driver. No alternative strategy or quote calculation.
use crate::{
    Result,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    rest::Client,
    session::Session,
};
use mm_core::{
    engine::{Engine, Event, Work},
    fencing::{Authority, ClockSample},
    request_budget::TimeRange,
    service::Kind,
};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    time::Instant,
};
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub bootstrap: crate::bootstrap::Policy,
    pub recovery: crate::auto_recovery::Policy,
    pub emergency_only: bool,
    pub authority: PathBuf,
    pub owner: String,
    pub clock_epoch: String,
    pub lease_ms: u64,
    pub maximum_admission_ms: u64,
    pub scheduling: Scheduling,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scheduling {
    pub decision_ms: u64,
    pub delivery_margin_ms: u64,
    pub maximum_unconverged_cycles: u32,
    pub maximum_recovery_backoff_ms: u64,
    pub watchdog_maximum_source_records: usize,
}

impl Scheduling {
    pub(crate) fn control_ms(&self) -> u64 {
        self.decision_ms.min(self.delivery_margin_ms)
    }
}

impl Config {
    pub(crate) fn network_timeout_ms(&self) -> Result<u64> {
        let s = &self.scheduling;
        if [s.decision_ms, s.delivery_margin_ms, s.maximum_recovery_backoff_ms].contains(&0)
            || s.maximum_unconverged_cycles == 0
            || s.watchdog_maximum_source_records == 0
        {
            return Err("execution.scheduling bounds must be positive".into());
        }
        if self.lease_ms == 0 {
            return Err("lease must be positive".into());
        }
        self.maximum_admission_ms.checked_sub(s.decision_ms)
            .and_then(|left| left.checked_sub(s.delivery_margin_ms))
            .filter(|timeout| *timeout > 0)
            .ok_or_else(|| "admission leaves no network time after decision and delivery".into())
    }
}

#[derive(Clone)]
pub struct Clock {
    pub origin: Instant,
    pub base_ns: u64,
    pub epoch: String,
}
impl Clock {
    pub(crate) fn now_ns(&self) -> Result<u64> {
        self.base_ns
            .checked_add(
                u64::try_from(self.origin.elapsed().as_nanos()).map_err(|_| "clock overflow")?,
            )
            .ok_or("clock overflow".into())
    }
    pub(crate) fn fencing_sample(&self) -> Result<ClockSample> {
        Self::sample_epoch(&self.epoch)
    }
    pub(crate) fn sample_epoch(epoch: &str) -> Result<ClockSample> {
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
            epoch: epoch.to_owned(),
            lower_ns: n,
            upper_ns: n,
        })
    }
}
struct IdentityCheck {
    service: u64,
    command_id: u64,
    lower_ms: u64,
    answer: std::sync::mpsc::Receiver<Result<IdentityAnswer>>,
}

struct IdentityAnswer {
    sent_ns: u64,
    receive_ns: u64,
    response: crate::rest::Response,
}

pub struct Driver {
    bootstrap_proof: Option<crate::bootstrap::Proof>,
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
    last_light: Option<LightStart>,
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
    // Owns a durable Attempt, never a permit until the first handoff.
    staged_leg: Option<crate::execution::AsyncDispatch>,
    /// At most one already-sent sibling can wait alongside the only
    /// writable slot. Each owns its own response, accounting and timeout.
    sent_leg: Option<crate::execution::AsyncDispatch>,
    /// The end of the writer lease as last acquired or renewed (fencing
    /// clock), and the lease left at each renewal since the service loop
    /// last took them (`take_lease_margins`).
    lease_until_ns: u64,
    lease_margins: Vec<u64>,
    /// Local times of the order write that just finished, until the service
    /// loop takes them for its latency windows.
    send_trace: Option<crate::execution::SendTrace>,
    dispatch_paused: bool,
    /// Holds a released write back before a hard fact is applied; given to
    /// the engine on the first tick.
    hold: crate::execution::Hold,
    hold_bound: bool,
    /// Ends the service thread's idle park when an order write is handed
    /// to its socket or its response has arrived.
    waker: Option<crate::wake::Waker>,
    watchdog: Option<crate::watchdog::Readiness>,
    watchdog_seen: bool,
    // Diagnostic only. Never reuse this sample to authorize a send.
    pub(crate) watchdog_check: Option<(u64, bool)>,
    config: Config,
    authority: Authority,
    term: u64,
    credentials: Credentials,
    client: Client,
    /// The one ordinary command connection (ws-fapi, `command_link`): the
    /// only path of a post, an amendment or an economic cancel. None until
    /// the daemon connects it; ordinary commands are not admitted without
    /// it. Protection never uses it.
    command_io: Option<std::sync::Arc<crate::network::command::CommandIo>>,
    /// A new command connection is ready: the ordinary commands whose
    /// outcome is unknown are checked by identity (`order.status`) before
    /// any other way (final design "Binance 连接").
    verify_unknown: bool,
    /// The epoch of the command connection that is sending, from its
    /// session events: a light refresh's account reads go by it
    /// (`driver::RecoveryTransport::account_read`), and stop when the connection is unavailable.
    command_sending: Option<u64>,
    /// The counts the command connection's own answers reported (its
    /// `session.logon`), booked on the next turn that has its accounting
    /// time, as every command answer is (`execution::record_usage`).
    session_counters: Vec<([u64; 2], std::collections::BTreeMap<String, u64>)>,
    /// Why there is no ordinary command connection (its key or its start
    /// failed): ordinary commands are not admitted, protection runs as ever.
    command_unavailable: Option<String>,
    verifications: Vec<IdentityCheck>,
    identity_workers: crate::service::TaskPool,
    clock: Clock,
    last_renew: Instant,
    maximum_bytes: usize,
    runlog: crate::runlog::RunLog,
    // Start time and service id of the open recovery round, for its record.
    recovery_round: Option<(Instant, u64)>,
    /// Periodic venue clock check (Binance only).
    clock_check: Option<crate::clock_check::ClockCheck>,
    initial_clock_verified: bool,
    delivery_budget_ms: u64,
}
/// One journaled step of the protection round (the Driver's safe exit,
/// after T or on a latched halt): the Core's next bounded exit plan
/// (`State::exit_plan`: cancels of the own orders first, then one
/// reduce-only order sized by `disposal_available`), committed as a
/// `SafeExit` whose commands expire after three admission windows. None
/// when the Core has no step or its plan sends nothing, or when the Core
/// refuses the step. Its commands take the Core's next command ids.
pub(crate) struct ExitStep {
    pub(crate) exit: mm_core::engine::SafeExit,
    pub(crate) commands: usize,
}

pub(crate) fn journal_exit_step(engine: &mut Engine, now: u64, admission_ns: u64) -> Result<Option<ExitStep>> {
    let first_command_id = engine.state().next_command_id()?;
    let Some((exit, plan)) = engine.state().exit_plan(now, first_command_id)? else {
        return Ok(None);
    };
    if plan.commands.is_empty() {
        return Ok(None);
    }
    let expires_ns = now
        .checked_add(admission_ns.checked_mul(3).ok_or("emergency TTL overflow")?)
        .ok_or("emergency deadline overflow")?;
    let commands = plan.commands.len();
    let applied = engine
        .apply(mm_core::engine::Event::SafeExit { exit: exit.clone(), plan, now_ns: now, expires_ns })
        .is_ok();
    Ok(applied.then_some(ExitStep { exit, commands }))
}

impl Driver {
    pub(crate) fn trading_send_counts(&self) -> crate::rest::TradingSendCounts {
        self.client.trading_send_counts()
    }
    /// The lease left at each renewal since the last call (ns).
    pub(crate) fn take_lease_margins(&mut self) -> std::vec::Drain<'_, u64> {
        self.lease_margins.drain(..)
    }
    pub(crate) fn take_send_trace(&mut self) -> Option<crate::execution::SendTrace> {
        self.send_trace.take()
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_claim(
        config: Config,
        binding: &Binding,
        origin: Instant,
        base_ns: u64,
        timeout_ms: u64,
        maximum_bytes: usize,
        delivery_budget_ms: u64,
        observed: &mm_core::fencing::Lease,
        configuration_hash: String,
    ) -> Result<Self> {
        if config.owner.is_empty()
            || config.clock_epoch.is_empty()
            || config.network_timeout_ms()? != timeout_ms
            || config.lease_ms
                <= config
                    .maximum_admission_ms
                    .checked_mul(3)
                    .ok_or("lease bound overflow")?
        {
            return Err("invalid driver lease/write bounds".into());
        }
        let ceiling = config.scheduling.decision_ms.checked_mul(1_000_000)
            .ok_or("decision budget overflow")?;
        mm_core::control::select::EVENT_THREAD_COMPUTE_BUDGET_NS.with(|budget| budget.set(ceiling));
        crate::model_lifecycle::resource_pressure::set_application_ceiling(ceiling);
        let client = Client::new(
            binding.venue, binding.environment, std::time::Duration::from_millis(timeout_ms), maximum_bytes,
        )?;
        let credentials = Credentials::from_env()?;
        // Startup has no network side channel. The first server clock read
        // uses the same durable admission/raw/proof path as periodic checks.
        let clock_check = Some(crate::clock_check::ClockCheck::new(
            timeout_ms,
            config.maximum_admission_ms,
            Instant::now(),
        )?);
        let clock = Clock {
            origin,
            base_ns,
            epoch: config.clock_epoch.clone(),
        };
        // Cold executable hashing can take longer than the writer lease.
        // Establish the expected identity before taking the term. Live
        // heartbeat, lock and term checks still guard every risk increase.
        let watchdog = if config.emergency_only { None } else {
            Some(crate::watchdog::Readiness::new(
                config.authority.clone(), configuration_hash, binding, &credentials,
            )?)
        };
        let authority = Authority::open(&config.authority, maximum_bytes)?;
        let (term, lease_until_ns) = if config.emergency_only {
            let term = observed.term;
            // The claimant (a watchdog takeover) replayed its ledger after
            // taking the term, without renewing: a long replay let the lease
            // lapse and every restart failed the same check (Tokyo
            // 2026-12-14 03:02–03:15, 286 MB emergency WAL, 6 s lease).
            // Resume the same term if nobody else took the authority
            // (`Authority::reclaim`), then require the full write window.
            authority.reclaim(
                &config.owner,
                term,
                &clock.fencing_sample()?,
                config.lease_ms.checked_mul(1_000_000).ok_or("lease overflow")?,
            )?;
            let guard = authority.guard(
                &config.owner,
                term,
                &clock.fencing_sample()?,
                config
                    .maximum_admission_ms
                    .checked_mul(1_000_000)
                    .ok_or("guard overflow")?,
            )?;
            (term, guard.lease.valid_until_ns)
        } else {
            // Compare against the pre-replay record under the publication
            // lock. Even an already-expired intervening term invalidates
            // the ledger selected at startup.
            let lease = authority.takeover(
                &config.owner,
                &clock.fencing_sample()?,
                config
                    .lease_ms
                    .checked_mul(1_000_000)
                    .ok_or("lease overflow")?,
                observed,
            )?.ok_or("authority changed during primary recovery")?;
            (lease.term, lease.valid_until_ns)
        };
        config.recovery.validate()?;
        Ok(Self {
            bootstrap_proof: None,
            recovery: None,
            refresh: None,
            full_required: true,
            last_full_started_ns: None,
            last_light: None,
            last_recovery_ns: 0,
            refresh_forced_for: None,
            renewal_deferred_until_ns: 0,
            backoff: RecoveryBackoff::default(),
            reads: crate::service::AsyncReads::with_capacity(RECOVERY_READS_IN_FLIGHT),
            protection: crate::service::AsyncReads::default(),
            command_io: None,
            verify_unknown: false,
            command_sending: None,
            session_counters: Vec::new(),
            command_unavailable: None,
            verifications: Vec::new(),
            identity_workers: crate::service::TaskPool::new("order-identity"),
            dispatch: None,
            staged_leg: None,
            sent_leg: None,
            send_trace: None,
            dispatch_paused: false,
            hold: crate::execution::Hold::default(),
            hold_bound: false,
            waker: None,
            watchdog,
            watchdog_seen: false,
            watchdog_check: None,
            config,
            authority,
            term,
            credentials,
            client,
            clock,
            last_renew: Instant::now(),
            lease_until_ns,
            lease_margins: Vec::new(),
            maximum_bytes,
            runlog: crate::runlog::RunLog::disabled(),
            recovery_round: None,
            clock_check,
            initial_clock_verified: false,
            delivery_budget_ms,
        })
    }
    pub fn set_runlog(&mut self, runlog: crate::runlog::RunLog) {
        self.runlog = runlog;
    }
    pub(crate) fn set_waker(&mut self, waker: crate::wake::Waker) {
        self.waker = Some(waker);
    }
    /// The identity check of ordinary commands whose outcome is unknown,
    /// once a new command connection is ready (final design
    /// "Binance 连接": by identity, never a resend). Each check is one `order.status`
    /// (by `origClientOrderId`) admitted by the Core's request budget as a
    /// service read (`Kind::WsOrderStatus`) and run off this thread; an
    /// answer with the order books it by the outcome rules (the order the
    /// venue reports, `reconcile::receipt`); no order, a refusal or an
    /// unknown answer leaves the command to the existing reconciliation.
    /// Returns whether a durable step was taken.
    fn verify_identities(
        &mut self, engine: &mut Engine, session: &Session, now: u64, time: TimeRange, timestamp_ms: u64,
    ) -> Result<bool> {
        use crate::network::command::{CommandWrite, WsMethod};
        let mut stepped = false;
        // The session answers' counts, by the path every answer takes.
        for (services, counters) in std::mem::take(&mut self.session_counters) {
            let used: std::collections::BTreeMap<_, _> = counters.into_iter()
                .filter(|(name, _)| engine.state().requests.budget.limits.get(name)
                    .is_some_and(|limit| crate::rest::counter_window_ms(name) == Some(limit.window_ms))).collect();
            if used.is_empty() { continue; }
            let upper_ms = crate::rest::system_wall_ms()?
                .saturating_add(crate::clock_check::uncertainty_ms(engine.state()));
            // The same inclusive session counter can cover both setup
            // requests. Reconcile by exact durable id, never by a pseudo-id.
            for id in services {
                let request = format!("service/{id}");
                let Some(reservation) = engine.state().requests.budget.reservations.get(&request) else { continue };
                let range = TimeRange { lower_ms: reservation.interval.lower_ms, upper_ms };
                if range.upper_ms < range.lower_ms || range.upper_ms - range.lower_ms > mm_core::request_budget::MAXIMUM_ACCOUNTING_RANGE_MS {
                    continue;
                }
                engine.apply(Event::RequestObserved { time: range, used: used.clone(), request: Some(request) })?;
                stepped = true;
            }
        }
        // Answers first.
        let mut index = 0;
        while index < self.verifications.len() {
            let answer = match self.verifications[index].answer.try_recv() {
                Ok(answer) => Some(answer),
                Err(std::sync::mpsc::TryRecvError::Empty) => { index += 1; continue; }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
            };
            let IdentityCheck { service, command_id, lower_ms, .. } = self.verifications.remove(index);
            let answer = answer.and_then(|answer| answer.ok());
            let admitted = engine.state().services.contains_key(&service);
            // A status query owns a service reservation, independent of
            // the original write. Even a late answer can restrict trading.
            let mut evidence = None;
            if let Some(IdentityAnswer { sent_ns, receive_ns, response: raw }) = &answer {
                let payload = serde_json::to_vec(raw).map_err(|error| error.to_string())?;
                if !admitted || payload.len() > self.maximum_bytes || receive_ns < sent_ns {
                    crate::execution::record_restrictions(engine, raw)?;
                } else {
                    evidence = Some(crate::hash(&payload));
                    engine.apply(Event::OrderQueryResponse {
                        command_id, receive_ns: *receive_ns, payload,
                    })?;
                    // The admission interval includes a future network timeout.
                    // Bound this observation by the actual collection time.
                    let upper_ms = crate::rest::system_wall_ms()?
                        .saturating_add(crate::clock_check::uncertainty_ms(engine.state()));
                    crate::execution::record_usage(engine, raw,
                        TimeRange { lower_ms, upper_ms }, Some(format!("service/{service}")))?;
                }
                stepped = true;
            }
            if !admitted {
                continue;
            }
            engine.apply(mm_core::engine::Event::ServiceResult { id: service, evidence_hash: evidence.clone() })?;
            stepped = true;
            if let (Some(IdentityAnswer { response, sent_ns, .. }), Some(evidence)) = (answer, evidence)
                && let Some(mut receipt) = crate::command_link::identity_receipt(
                    session.binding(), engine.state(), command_id, &response, sent_ns,
                )
            {
                receipt.evidence = evidence;
                // A receipt the Core does not accept leaves the command to
                // reconciliation; it never stops this turn.
                if let Err(reason) = engine.apply(mm_core::engine::Event::Receipt(receipt)) {
                    self.runlog.emit(crate::runlog::Event::new(crate::runlog::Category::Command, crate::runlog::Reason::CommandIdentityUnbooked)
                        .command(command_id).detail(&format!("identity check not booked: {reason}")));
                }
            }
        }
        if !self.verify_unknown || self.command_sending.is_none() || stepped {
            return Ok(stepped);
        }
        // Set by the connection's EpochStarted: it is ready to send.
        let Some(io) = self.command_io.clone() else { return Ok(stepped) };
        self.verify_unknown = false;
        let unknown: Vec<u64> = engine.state().commands.iter()
            .filter(|(id, intent)| intent.status == mm_core::engine::CommandStatus::Unknown && intent.is_ordinary()
                && !self.verifications.iter().any(|check| check.command_id == **id))
            .map(|(id, _)| *id)
            .collect();
        for command_id in unknown {
            let action = &engine.state().commands[&command_id].command.action;
            let order_id = match action {
                mm_core::joint::control::Action::Post { key, .. }
                | mm_core::joint::control::Action::Amend { key, .. }
                | mm_core::joint::control::Action::Cancel { key } => key.id,
                mm_core::joint::control::Action::Reduce { .. } => continue,
            };
            let params = std::collections::BTreeMap::from([
                ("symbol".to_string(), session.binding().contract.identity.instrument.clone()),
                ("origClientOrderId".to_string(), session.binding().client_id(order_id)?),
            ]);
            // The bounds and the authority of every venue read (as
            // `service::AsyncReads::poll`): the read completes inside its
            // accounting window, and this process still holds the write
            // authority (a process taken over sends nothing).
            let timeout_ns = u64::try_from(self.client.timeout().as_nanos()).map_err(|_| "timeout overflow")?;
            let timeout_ms = u64::try_from(self.client.timeout().as_millis()).map_err(|_| "timeout overflow")?;
            let admission_ns = self.config.maximum_admission_ms.checked_mul(1_000_000).ok_or("admission overflow")?;
            if timeout_ns > admission_ns
                || timestamp_ms < time.lower_ms
                || timestamp_ms.checked_add(self.config.maximum_admission_ms)
                    .and_then(|at| at.checked_add(timeout_ms))
                    .is_none_or(|end| end > time.upper_ms)
            {
                self.verify_unknown = true;
                return Ok(stepped);
            }
            let sample = self.clock.fencing_sample()?;
            let guard = self.authority.guard(&self.config.owner, self.term, &sample, timeout_ns)?;
            let service = engine.state().last_service_id.checked_add(1).ok_or("service id overflow")?;
            let request_hash = mm_core::joint::controller::fingerprint(&("order.status", &params))?;
            let until = std::time::Instant::now().checked_add(self.client.timeout()).ok_or("identity check deadline overflow")?;
            let write = CommandWrite {
                command_id, attempt: service, method: WsMethod::Status, params,
                deadline_ns: now.checked_add(timeout_ns).ok_or("identity check deadline overflow")?,
            };
            if let Err(reason) = engine.apply(mm_core::engine::Event::ServiceAttempt(mm_core::service::Attempt {
                id: service, kind: mm_core::service::Kind::WsOrderStatus, request_hash, now_ns: now, accounting_time: time,
            })) {
                // A reconnect can coincide with a throttle. Leave the
                // remaining unknowns to reconciliation without resending.
                if budget_refused(&reason) { return Ok(stepped); }
                return Err(reason);
            }
            stepped = true;
            // A read cannot change venue state: the lease is not held over
            // the network wait (as `service::AsyncReads`).
            drop(guard);
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let worker_io = std::sync::Arc::clone(&io);
            let waker = self.waker.clone();
            if let Err(reason) = self.identity_workers.dispatch(move || {
                let answer = match worker_io.send(write) {
                    Ok(handoff) => crate::command_link::timed_response(worker_io.wait(&handoff, until))
                        .map(|(response, receive_ns)| IdentityAnswer {
                            sent_ns: handoff.sent_ns, receive_ns, response,
                        }),
                    Err(refused) => Err(format!("identity check not sent: {refused:?}")),
                };
                let _ = sender.send(answer);
                if let Some(waker) = &waker { waker.wake(); }
            }, self.verifications.len() + 1) {
                engine.apply(mm_core::engine::Event::ServiceResult { id: service, evidence_hash: None })?;
                return Err(reason);
            }
            self.verifications.push(IdentityCheck {
                service, command_id, lower_ms: time.lower_ms, answer: receiver,
            });
        }
        Ok(stepped)
    }

    /// No ordinary command connection (its key or start failed, `reason`):
    /// ordinary commands are not admitted; protection keeps its REST path.
    pub(crate) fn command_connection_unavailable(&mut self, reason: String) {
        self.runlog.emit(crate::runlog::Event::new(crate::runlog::Category::Fault, crate::runlog::Reason::CommandConnectionUnavailable)
            .detail(&reason));
        self.command_unavailable = Some(reason);
    }

    /// Why ordinary commands are not admitted, when there is no command
    /// connection (for the status page).
    pub(crate) fn command_unavailable(&self) -> Option<&str> {
        self.command_unavailable.as_deref()
    }

    /// Start the ordinary command connection (ws-fapi, `CommandIo`): its IO
    /// thread connects, rotates and reconnects; deadlines are on this
    /// driver's monotonic clock (`write_deadline`).
    pub(crate) fn start_command_connection(
        &mut self, signing: crate::network::command::Signing, policy: crate::network::command::ConnectPolicy,
        waker: crate::wake::Waker, broker: std::sync::Arc<crate::broker::Broker>,
    ) -> Result<()> {
        // The run: the authority term this driver writes under and this
        // process's start (wall nanoseconds), so request ids never repeat
        // across restarts under one term.
        let started = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| "system clock before the epoch")?.as_nanos();
        let run = format!("t{}s{started}", self.term);
        self.runlog.emit(crate::runlog::Event::new(crate::runlog::Category::Connection, crate::runlog::Reason::CommandConnectionReady)
            .detail(&format!("command connection run {run}")));
        let io = std::sync::Arc::new(crate::network::command::CommandIo::start(
            signing, &run, policy, self.clock.clone(), waker, broker,
        )?);
        self.command_io = Some(io);
        Ok(())
    }

    /// The command connection's session events into the run log; a new
    /// sending epoch starts the identity checks of unknown commands.
    fn note_command_session(&mut self, engine: &mut Engine) -> Result<()> {
        use crate::network::command::CommandEvent;
        use crate::runlog::{Category, Event, Reason};
        let Some(io) = &self.command_io else { return Ok(()) };
        while let Some(mut event) = io.take_session_event() {
            let reason = match &event {
                CommandEvent::EpochStarted { epoch, .. } => {
                    self.verify_unknown = true;
                    self.command_sending = Some(*epoch);
                    Reason::CommandConnectionReady
                }
                CommandEvent::EpochEnded { epoch, .. } => {
                    // A rotated connection ends after its successor started.
                    if epoch.is_some() && *epoch == self.command_sending {
                        self.command_sending = None;
                    }
                    Reason::CommandConnectionEnded
                }
                CommandEvent::AuthRevoked { .. } => {
                    self.command_sending = None;
                    Reason::CommandAuthRevoked
                }
                CommandEvent::SetupRefused { .. } => Reason::CommandSetupRefused,
                CommandEvent::SessionAnswered { rate_limits, services, code, .. } => {
                    // The logon permit already reports any throttle to the broker.
                    if code.as_ref().is_some_and(crate::outcome::is_account_restricted) {
                        crate::execution::restrict_account(engine)?;
                    }
                    match rate_limits {
                        Ok(windows) => self.session_counters.push((*services, crate::binance_request_load::ws_counters(windows))),
                        Err(reason) => self.runlog.emit(Event::new(Category::Connection, Reason::CommandSessionAnswered)
                            .detail(&format!("unreadable rateLimits: {reason}"))),
                    }
                    Reason::CommandSessionAnswered
                }
                _ => Reason::CommandLateAnswer,
            };
            let detail = match &event {
                CommandEvent::Accepted { request_id, receive_ns, .. } =>
                    format!("late result request_id={request_id} receive_ns={receive_ns}"),
                _ => format!("{event:?}"),
            };
            self.runlog.emit(Event::new(Category::Connection, reason).detail(&detail));
            // The original waiter saw Unknown or timed out. A later
            // answer cannot settle an order or release request capacity.
            // Its account-wide restrictions still precede the next send.
            if let CommandEvent::ErrorResponse { rate_limits, .. } | CommandEvent::Throttled { rate_limits, .. } = &mut event {
                *rate_limits = Ok(std::collections::BTreeMap::new());
                let raw = crate::command_link::response_of(Some(event))?;
                crate::execution::record_restrictions(engine, &raw)?;
            }
        }
        Ok(())
    }
    fn note_recovery(&mut self, engine: &Engine, reason: crate::runlog::Reason) {
        self.log_cycle(engine, reason, false, None);
    }
    fn note_recovery_failed(&mut self, engine: &Engine, reason: &str) {
        self.log_cycle(engine, crate::runlog::Reason::RecoveryAbandoned, false, Some(reason));
    }
    fn note_renewal_lost(&self, engine: &Engine, reason: &str) {
        use crate::runlog::{Category, Event, Reason};
        self.runlog.emit(
            Event::new(Category::Gate, Reason::DeadmanRenewalLost)
                .wal_seq(engine.wal_sequence())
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
        use crate::runlog::{Category, Event, Reason};
        let reduce = u64::from(tier == mm_core::engine::ExitTier::Reduce);
        let mut event = Event::new(Category::Emergency, Reason::EmergencyPlanPrepared)
            .wal_seq(engine.wal_sequence())
            .value("commands", commands as u64)
            .value("reduce_tier", reduce);
        if let Some(residual) = residual {
            event = event.detail(residual);
        }
        self.runlog.emit(event);
        self.runlog.fault(Reason::EmergencyPlanPrepared, residual, engine.state());
    }
    pub fn admit_stream(
        &self,
        engine: &mut Engine,
        kind: mm_core::service::Kind,
    ) -> Result<crate::broker::Ticket> {
        let proof = self.bootstrap_proof.as_ref().ok_or("request budget bootstrap not complete")?;
        if !self.initial_clock_verified && !matches!(kind, Kind::PublicRead | Kind::WsConnect |
            Kind::WsCommandHandshake | Kind::QueryWeighted { weight: 1 }) {
            return Err("initial server clock authority unavailable".into());
        }
        let time = self.accounting_policy(engine.state())?.range(crate::rest::system_wall_ms()?)?;
        proof.ensure_windows(engine, time)?;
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
        // The broker ticket authorizes a socket operation. Persist its
        // service attempt before making that ticket visible to any worker.
        engine.commit_pending()?;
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
        counters: std::collections::BTreeMap<String, u64>,
    ) -> Result<()> {
        let interval = engine.state().services.get(&id).map(|record| record.attempt.accounting_time);
        // Late throttles still bind the shared pool after service retirement.
        if engine.state().services.contains_key(&id) {
            engine.apply(mm_core::engine::Event::ServiceResult {
                id,
                evidence_hash: evidence,
            })?;
        } else if !matches!(status, Some(418 | 429)) {
            return Ok(());
        }
        let Some(status) = status else {
            return Ok(());
        };
        let now = crate::rest::system_wall_ms()?;
        // The venue's clock is within its calibrated uncertainty of ours.
        let uncertainty = crate::clock_check::uncertainty_ms(engine.state());
        if matches!(status, 418 | 429) {
            engine.apply(mm_core::engine::Event::RequestThrottled {
                upper_server_ms: now.saturating_add(uncertainty),
                retry_after_ms: retry.map(|r| r.saturating_mul(1000)),
                ban: status == 418,
            })?;
            engine.commit_pending()?;
        } else if (200..300).contains(&status) && let Some(time) = interval {
            crate::execution::settle_throttle(engine, time.lower_ms)?;
        }
        if let Some(time) = interval {
            let upper_ms = now.saturating_add(uncertainty);
            let used: std::collections::BTreeMap<_, _> = counters.into_iter().filter(|(name, _)|
                engine.state().requests.budget.limits.get(name).is_some_and(|limit|
                    Some(limit.window_ms) == crate::rest::counter_window_ms(name))).collect();
            if !used.is_empty() && upper_ms >= time.lower_ms &&
                upper_ms - time.lower_ms <= mm_core::request_budget::MAXIMUM_ACCOUNTING_RANGE_MS {
                engine.apply(Event::RequestObserved {
                    time: TimeRange { lower_ms: time.lower_ms, upper_ms }, used,
                    request: Some(format!("service/{id}")),
                })?;
            }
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
        allow_start: bool,
    ) -> Result<()> {
        use crate::clock_check::Outcome;
        use crate::runlog::{Category, Event, Reason};
        let Some(mut check) = self.clock_check.take() else {
            return Ok(());
        };
        let result = check
            .poll(engine, &self.clock)
            .and_then(|done| match done {
                Some(outcome) => Ok(Some(outcome)),
                None if allow_start => check.start(
                    engine,
                    now,
                    wall_ms,
                    |engine| self.admit_stream(engine, Kind::QueryWeighted { weight: 1 }),
                    &self.client,
                    &self.clock,
                ),
                None => Ok(None),
            });
        let result = result.and_then(|outcome| {
            if !self.initial_clock_verified
                && let Some(Outcome::Within((lower, upper))) = &outcome
            {
                let round_trip = upper
                    .checked_sub(*lower)
                    .and_then(|v| u64::try_from(v).ok())
                    .ok_or("clock round trip overflow")?;
                crate::rest::check_delivery_budget(self.delivery_budget_ms, round_trip, self.config.scheduling.delivery_margin_ms)?;
                self.initial_clock_verified = true;
            }
            Ok(outcome)
        });
        session.set_clear_clock_halt_on_reconcile(self.initial_clock_verified && !check.tripped());
        self.clock_check = Some(check);
        match result? {
            Some(Outcome::Tripped(reason)) => self.runlog.emit(
                Event::new(Category::Trip, Reason::ServerClockOutOfBounds)
                    .wal_seq(engine.wal_sequence())
                    .detail(&reason),
            ),
            Some(Outcome::Failed(reason)) => self.runlog.emit(
                Event::new(Category::Recovery, Reason::ServerClockCheckFailed).detail(&reason),
            ),
            Some(Outcome::Within(_)) | None => {}
        }
        Ok(())
    }
    fn watchdog_ready(&mut self) -> Result<()> {
        if self.config.emergency_only {
            return Ok(());
        }
        let proof = self
            .watchdog
            .as_ref()
            .ok_or(crate::watchdog::WATCHDOG_UNAVAILABLE)?;
        let sample = self.clock.fencing_sample()?;
        let budget = self
            .config
            .maximum_admission_ms
            .checked_mul(1_000_000)
            .ok_or("watchdog write budget overflow")?;
        let guard = self
            .authority
            .guard(&self.config.owner, self.term, &sample, budget)?;
        proof.check(&guard.lease, &sample, budget).map(|_| ())
    }
    pub fn reset_recovery(&mut self, engine: &mut Engine) -> Result<()> {
        let now = self.clock.now_ns()?;
        if let Some(check) = &mut self.clock_check {
            check.invalidate(engine, now)?;
        }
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
    pub fn reset_clock_epoch(&mut self, engine: &mut Engine) -> Result<()> {
        self.reset_recovery(engine)?;
        self.initial_clock_verified = false;
        self.bootstrap_proof = None;
        Ok(())
    }
    /// Checks an order write that has not yet reached its socket against
    /// the latest committed state once its attempt is durable, after a
    /// batch of ingress records was applied: health is derived from the committed
    /// facts (`Session::refresh_health`), then the write's admission checks
    /// are run again (`AsyncDispatch::recheck`). A write that still passes
    /// goes on; one that fails is revoked, nothing is sent, and its refusal
    /// (`not-sent`) reaches the kernel at the next poll, after which the
    /// model decides again. A record alone never revokes a write.
    pub fn revalidate_pending(&mut self, engine: &mut Engine, session: &Session) -> Result<()> {
        let Some(task) = self.dispatch.as_mut().filter(|task| task.unsent()) else {
            return Ok(());
        };
        let refresh_health = !task.is_cancel() && !self.protection.write_pending();
        let clock = &self.clock;
        if let Some(reason) = task.revalidate(engine, |engine| {
            if refresh_health {
                session.refresh_health(engine, clock.now_ns()?)?;
            }
            clock.now_ns()
        })? {
            use crate::runlog::{Category, Event, Reason};
            self.runlog.emit(Event::new(Category::Command, Reason::CommandRevokedAfterAttempt)
                .command(task.command_id())
                .state_sequence(engine.state().sequence)
                .detail(&reason));
        }
        Ok(())
    }
    pub fn invalidate_pending(&mut self) {
        if let Some(task) = &self.staged_leg { task.cancel_unsent(); }
        if let Some(task) = &self.dispatch {
            task.cancel_unsent();
        }
    }
    /// A write started during the turn waits for the turn's end. One
    /// already released is not held back for the turn as such: only a hard
    /// fact applied in it holds it (`execution::Hold`), so a run of market
    /// records does not make its worker repeat the lease and readiness
    /// reads again and again while the market moves.
    pub(crate) fn begin_mutation_turn(&mut self) {
        self.dispatch_paused = true;
    }
    pub(crate) fn unsent_dispatch(&self) -> bool {
        self.dispatch.as_ref().is_some_and(|task| task.unsent())
    }
    pub(crate) fn release_cancel(&mut self, engine: &mut Engine, session: &Session) -> Result<()> {
        if self.dispatch.as_ref().is_some_and(|task| task.is_cancel() && task.unsent()) {
            self.revalidate_pending(engine, session)?;
            if self.resume_dispatch(engine)? {
                engine.flush_pending_async()?;
            }
        }
        Ok(())
    }
    fn resume_dispatch(&mut self, engine: &mut Engine) -> Result<bool> {
        let Some(task) = &mut self.dispatch else { return Ok(false) };
        if !task.resume() { return Ok(false); }
        // WS resume is synchronous. Journal delivery before any inbound
        // evidence (including a peer's answer) can close the decision.
        task.record_sent(engine)?;
        if let Some(peer) = task.ws_handoff()
            && let Some(mut next) = self.staged_leg.take() {
            self.sent_leg = self.dispatch.take();
            next.bind_peer(Some(peer));
            self.hold.bind(&next);
            let clock = &self.clock;
            // No intervening ingress. Sent is already in the Core and both
            // commands have independent deadlines, budgets and WAL identities.
            let revoked = next.revalidate(engine, |_| clock.now_ns())?;
            if let Some(reason) = revoked {
                use crate::runlog::{Category,Event,Reason};
                self.runlog.emit(Event::new(Category::Command,Reason::CommandRevokedAfterAttempt)
                    .command(next.command_id()).state_sequence(engine.state().sequence).detail(&reason));
            }
            if next.resume() { next.record_sent(engine)?; }
            self.dispatch = Some(next);
        }
        if let Some(waker) = &self.waker { waker.wake(); }
        Ok(true)
    }
    pub(crate) fn finish_mutation_turn(&mut self, engine: &mut Engine) -> Result<()> {
        self.dispatch_paused = false;
        self.resume_dispatch(engine)?;
        Ok(())
    }
    pub fn begin_shutdown(&mut self, engine: &mut Engine) -> Result<()> {
        self.note_abandoned_in_flight(engine, STOP_ABANDONED);
        self.invalidate_pending();
        self.protection.cancel_unsent();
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
    /// Journals the derived protective command or bound disposal flow. A
    /// refused step (e.g. command capacity held by UNKNOWN intents) is left
    /// for recovery to unblock; it must not stop the service mid-exit.
    fn plan_exit(&mut self, engine: &mut Engine, now: u64) -> Result<bool> {
        let admission_ns = self.config.maximum_admission_ms
            .checked_mul(1_000_000).ok_or("admission overflow")?;
        let Some(step) = journal_exit_step(engine, now, admission_ns)? else {
            return Ok(false);
        };
        self.note_emergency(engine, step.commands, step.exit.tier, step.exit.residual_reason.as_deref());
        Ok(true)
    }
    fn route_ready(&self, intent: &mm_core::engine::Intent) -> bool {
        !intent.is_ordinary() || (self.command_io.is_some() && self.command_sending.is_some())
    }
    fn safe_exit(
        &mut self,
        engine: &mut Engine,
        session: &Session,
        now: u64,
        time: TimeRange,
        timestamp: u64,
    ) -> Result<bool> {
        let prepared = engine
            .state()
            .pending_commands()
            .find(|(id, intent)| self.route_ready(intent) && engine.state().safety_sendable(*id, now))
            .map(|(id, _)| id);
        if let Some(command_id) = prepared {
            match self.start_dispatch(engine, session, command_id, time, timestamp) {
                Ok(()) => return Ok(true),
                Err(reason) if budget_refused(&reason) || reason == crate::execution::WRITE_NOT_COVERED => {
                    // The intent may expire while ingress or accounting catches
                    // up. Continue serving recovery and the expiry path.
                    return Ok(false);
                }
                Err(reason) => return Err(reason),
            }
        }
        // An expired unsent safety command would otherwise keep its order
        // marked pending and hide it from the next emergency step.
        if engine.state().pending_commands().any(|(_, intent)| {
            matches!(
                intent.status,
                mm_core::engine::CommandStatus::Waiting | mm_core::engine::CommandStatus::Prepared
            ) && now >= intent.expires_ns
        }) {
            engine.apply(mm_core::engine::Event::ExpireUnsent { now_ns: now })?;
            return Ok(true);
        }
        self.plan_exit(engine, now)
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
    /// A due light refresh runs if `auto_recovery::refresh_refusal` allows it;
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
        let light = &self.config.recovery.light;
        let spacing = light
            .full_spacing_ms
            .checked_mul(1_000_000)
            .ok_or("full spacing overflow")?;
        let full_ready = self
            .last_full_started_ns
            .is_none_or(|started| now.saturating_sub(started) >= spacing)
            && self.backoff.ready(now);
        if !full_ready && (!due || self.full_required) {
            return Ok(None);
        }
        let read_rules = full_ready && self.rules_due(engine, now)?;
        if self.full_required || read_rules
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
                && state.pending_commands().next().is_none();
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
    fn note_refresh(&mut self, engine: &Engine, reason: crate::runlog::Reason, detail: Option<&str>) {
        self.log_cycle(engine, reason, true, detail);
    }
    fn log_cycle(&mut self, engine: &Engine, reason: crate::runlog::Reason, light: bool, detail: Option<&str>) {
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
    pub fn mutation_inflight(&self) -> bool {
        self.dispatch.is_some() || self.sent_leg.is_some() || self.protection.write_pending()
    }

    /// Authorize overlap only for the two actual commands of one
    /// economic decision. The regular scheduler still admits the next
    /// command, and its own durable Attempt and final checks still apply.
    fn prepared_sibling(
        state: &mm_core::engine::State, first: &crate::execution::AsyncDispatch, now: u64,
    ) -> Option<u64> {
        use mm_core::engine::CommandStatus;
        if !first.awaiting_ws_answer() { return None; }
        let decision = state.last_decision.as_ref()?;
        let certificate = decision.certificate.as_ref()?;
        let [a, b] = decision.plan.commands.as_slice() else { return None };
        let (sent, next) = if a.id == first.command_id() { (a, b) }
            else if b.id == first.command_id() { (b, a) } else { return None };
        let issued = state.commands.get(&sent.id)?;
        let pending = state.commands.get(&next.id)?;
        (issued.status == CommandStatus::Attempted && issued.sent_ns.is_some()
            && pending.status == CommandStatus::Prepared && pending.attempted_ns.is_none()
            && pending.sent_ns.is_none() && now < pending.expires_ns && now < issued.expires_ns
            && &issued.command == sent && &pending.command == next
            && issued.decision_certificate.as_ref() == Some(certificate)
            && pending.decision_certificate.as_ref() == Some(certificate))
            .then_some(next.id)
    }

    fn withdraw_command(
        &self, engine: &mut Engine, command_id: u64, now: u64, timeout_ns: Option<u64>,
    ) -> Result<()> {
        use crate::runlog::{Category, Event, Reason};
        let sequence = engine.withdraw_unsent(command_id, now, timeout_ns)?;
        // An invalidated sibling can leave the opposite side uncovered.
        // Re-enter the scheduler on the current cut without waiting for
        // more market data. Never replay the withdrawn command.
        if let Some(waker) = &self.waker { waker.wake(); }
        let state = engine.state();
        let reason = state.commands.get(&command_id)
            .and_then(|intent| intent.resolved_evidence.as_deref())
            .unwrap_or("unknown");
        self.runlog.emit(Event::new(Category::Command, Reason::CommandWithdrawnBeforeAttempt)
            .command(command_id)
            .wal_seq(sequence)
            .state_sequence(state.sequence)
            .detail(reason));
        Ok(())
    }

    fn start_dispatch(
        &mut self, engine: &mut Engine, session: &Session, command_id: u64,
        time: TimeRange, timestamp: u64,
    ) -> Result<()> {
        if self.dispatch.is_some() {
            return Err("occupied command writer".into());
        }
        let sibling = if let Some(first) = &self.sent_leg
            && engine.state().commands.get(&command_id).is_some_and(|i| i.is_ordinary())
        {
            if Self::prepared_sibling(engine.state(), first, self.clock.now_ns()?) != Some(command_id) {
                return Err(crate::execution::WRITE_NOT_COVERED.into());
            }
            Some(first.ws_handoff().ok_or(crate::execution::WRITE_NOT_COVERED)?)
        } else { None };
        let options = self.config.dispatch_options(&self.authority, self.term, self.maximum_bytes, time, timestamp)?;
        let group = (|| {
            use mm_core::{engine::CommandStatus,joint::control::Action};
            if self.sent_leg.is_some() || self.config.emergency_only || self.staged_leg.is_some() {return None}
            let state=engine.state();
            let record=state.last_decision.as_ref()?;
            let [a,b]=record.plan.commands.as_slice() else {return None};
            let next=if a.id==command_id {b} else if b.id==command_id {a} else {return None};
            let head=state.commands.get(&command_id)?;
            let peer=state.commands.get(&next.id)?;
            let compatible=matches!((&head.command.action,&peer.command.action),
                (Action::Post{..}|Action::Amend{..},Action::Post{..}|Action::Amend{..})
                | (Action::Cancel{..},Action::Cancel{..}));
            (compatible && head.is_ordinary() && head.decision_certificate==peer.decision_certificate
                && head.decision_certificate==record.certificate && head.created_ns==peer.created_ns
                && peer.status==CommandStatus::Prepared && peer.attempted_ns.is_none()
                && peer.sent_ns.is_none() && peer.command==*next && self.route_ready(peer)
                && !peer.no_delivery_window(self.clock.now_ns().ok()?,self.client.timeout().as_nanos().try_into().ok()?))
                .then_some(next.id)
        })();
        let mut dispatch = crate::execution::AsyncDispatch::start(
            engine, session.binding(), command_id, &self.client, &self.credentials, options,
            &self.clock, self.config.authority.clone(), self.watchdog.clone(),
            self.dispatch_paused, self.waker.clone(),
            // A safety-priority cancel can still be an economic order.cancel.
            // The durable intent alone selects the wire and its request pool.
            self.command_io.as_ref(), sibling, group.is_some(),
        )?;
        dispatch.bind_decision_ingress(session.take_command_receive_ns(command_id));
        self.hold.bind(&dispatch);
        self.dispatch = Some(dispatch);
        if let Some(next)=group {
            let options=self.config.dispatch_options(&self.authority,self.term,self.maximum_bytes,time,timestamp)?;
            let result=crate::execution::AsyncDispatch::start(
                engine,session.binding(),next,&self.client,&self.credentials,options,
                &self.clock,self.config.authority.clone(),self.watchdog.clone(),
                true,self.waker.clone(),self.command_io.as_ref(),None,false);
            // The second Submitted record normally flushes both. Also
            // submit the head if the second admission never staged.
            engine.flush_pending_async()?;
            match result {
                Ok(mut peer)=>{
                    peer.bind_decision_ingress(session.take_command_receive_ns(next));
                    self.staged_leg=Some(peer);
                }
                Err(reason) if reason==crate::execution::WRITE_NOT_COVERED || budget_refused(&reason)=>{}
                Err(reason)=>return Err(reason),
            }
        }
        Ok(())
    }
    fn accounting_policy(&self, state: &mm_core::engine::State) -> Result<mm_core::input::AccountingTimePolicy> {
        Ok(mm_core::input::AccountingTimePolicy {
            uncertainty_ms: crate::clock_check::uncertainty_ms(state),
            admission_ms: self.config.maximum_admission_ms,
            timeout_ms: u64::try_from(self.client.timeout().as_millis()).map_err(|_| "timeout overflow")?,
        })
    }
    /// Read-only diagnostics for the same possible windows as admission.
    /// A reset estimate is a server timestamp, never a grant of credit.
    pub(crate) fn request_waits(&self, state: &mm_core::engine::State, message_wait_ms: u64) -> Result<Vec<serde_json::Value>> {
        let budget = &state.requests.budget;
        let policy = self.accounting_policy(state)?;
        let time = policy.range(crate::rest::system_wall_ms()?)?;
        let mut waits = Vec::new();
        if time.lower_ms < budget.blocked_until_ms {
            waits.push(serde_json::json!({"pool": "venue", "reason": "429/418 cooldown",
                "until_server_ms": budget.blocked_until_ms, "remaining_ms": budget.blocked_until_ms - time.lower_ms}));
        }
        for (pool, limit) in &budget.limits {
            if pool == "ws-message-local" {
                let delay = message_wait_ms;
                if delay > 0 {
                    waits.push(serde_json::json!({"pool": pool, "operation": "ws_message",
                        "reason": "rolling message capacity", "remaining_ms": delay,
                        "until_server_ms": time.lower_ms.saturating_add(delay)}));
                }
                continue;
            }
            let windows = budget.usage.get(pool);
            for start in budget.window_starts(pool, time)? {
                let usage = windows.and_then(|windows| windows.get(&start));
                let used = usage.map(|usage| usage.upper_bound()).transpose()?;
                let reserve = budget.protected.get(pool).copied().unwrap_or(0);
                let blocked: Vec<_> = state.requests.command_costs.iter().filter_map(|(name, costs)| {
                    let cost = costs.get(pool).copied().unwrap_or(0);
                    let protected = if matches!(name.as_str(), "place" | "amend") { reserve } else { 0 };
                    if cost == 0 && protected == 0 { return None; }
                    used.is_none_or(|n| n.saturating_add(cost).saturating_add(protected) > limit.capacity)
                        .then_some(name)
                }).collect();
                if blocked.is_empty() { continue; }
                let reset = start.saturating_add(limit.window_ms);
                waits.push(serde_json::json!({
                    "pool": pool, "operations": blocked, "window_start_ms": start,
                    "reason": if used.is_some() { "insufficient capacity" } else { "missing counter evidence" },
                    "used": used, "protected": reserve, "capacity": limit.capacity,
                    "until_server_ms": reset, "remaining_ms": reset.saturating_sub(time.lower_ms),
                }));
            }
            if let Some(rule) = budget.token_buckets.get(pool) {
                let token = budget.token_states.get(pool);
                let from = token.map_or(time.upper_ms, |t| t.updated_ms);
                let credit = token.map_or(0, |t| t.credit_units).saturating_add(
                    u128::from(time.lower_ms.saturating_sub(from)) * u128::from(rule.refill_tokens));
                for (name, costs) in &state.requests.command_costs {
                    let protected = if matches!(name.as_str(), "place" | "amend") {
                        budget.protected.get(pool).copied().unwrap_or(0)
                    } else { 0 };
                    let cost = costs.get(pool).copied().unwrap_or(0);
                    let needed = u128::from(cost.saturating_add(protected)) * u128::from(rule.refill_period_ms);
                    if credit >= needed { continue; }
                    let refill = (needed - credit).div_ceil(u128::from(rule.refill_tokens));
                    let reset = from.max(time.lower_ms).saturating_add(u64::try_from(refill).unwrap_or(u64::MAX));
                    waits.push(serde_json::json!({"pool":pool, "operation":name, "reason":"token refill",
                        "until_server_ms":reset, "remaining_ms":reset.saturating_sub(time.lower_ms)}));
                }
            }
        }
        Ok(waits)
    }
    pub fn public_ready(&self) -> bool {
        self.bootstrap_proof.is_some()
    }
    /// Do not repeatedly create listen keys while the connection pool
    /// is unknown. This is a hint only. Each write still needs its permit.
    pub(crate) fn stream_ready(&self, state: &mm_core::engine::State, private: bool) -> bool {
        if !self.public_ready() || (private && !self.initial_clock_verified) { return false; }
        let budget = &state.requests.budget;
        let Ok(wall) = crate::rest::system_wall_ms() else { return false };
        let now = wall.saturating_sub(crate::clock_check::uncertainty_ms(state))
            .max(budget.latest_server_lower_ms);
        if now < budget.blocked_until_ms { return false; }
        let operation = if private { "ws_connect" } else { "public_read" };
        state.requests.command_costs.get(operation).is_some_and(|costs| costs.iter().all(|(key, cost)| {
            let Some(limit) = budget.limits.get(key) else { return false };
            let start = now / limit.window_ms * limit.window_ms;
            budget.usage.get(key).and_then(|windows| windows.get(&start))
                .and_then(|usage| usage.upper_bound().ok())
                .is_some_and(|used| used.saturating_add(*cost) <= limit.capacity)
        }))
    }
    pub fn quiescent(&self) -> bool {
        !self.mutation_inflight()
    }
    /// Reserve the actual bounded protection plan before normal risk work.
    /// A configuration that cannot fit it locks risk while the existing
    /// safety scheduler continues to cancel, reconcile and reduce.
    fn protect_requests(&self, engine: &mut Engine) -> Result<bool> {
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
    fn poll_protection(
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
        self.note_command_session(engine)?;
        self.reads.collect_abandoned(engine)?;
        let protection_ready = self.protect_requests(engine)?;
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
            self.public_ready() && !mutation_inflight,
        )?;
        let now = self.clock.now_ns()?;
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
            self.revalidate_pending(engine, session)?;
            return Ok(Some(outcome));
        }
        if self.dispatch.is_some() {
            self.revalidate_pending(engine, session)?;
        }
        if let Some(task) = &mut self.dispatch {
            if let Some(outcome) = task.poll(engine)? {
                self.send_trace = Some(task.trace());
                self.dispatch = self.staged_leg.take();
                if let Some(peer)=&self.dispatch {
                    // No successful first handoff. Retire its paused peer
                    // through the ordinary not-sent receipt path.
                    peer.cancel_unsent();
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
        self.bootstrap_proof.as_ref().ok_or("bootstrap proof absent")?.ensure_windows(engine, time)?;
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
        let protective_write = if let Some(kind) = self.protection.pending_write_kind() {
            Some(kind)
        } else {
            match engine.next_work(now, next_id)? {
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
                _ => None,
            }
        };
        if let Some(kind) = protective_write {
            self.poll_protection(engine, session, kind, time, timestamp)?;
            return Ok(None);
        }
        // Safe exit outranks recovery: a prepared cancel/reduce is sent, and
        // the kernel's next emergency step is journaled, before account reads.
        if self.safe_exit(engine, session, now, time, timestamp)? {
            return Ok(None);
        }
        if self.verify_identities(engine, session, now, time, timestamp)? {
            return Ok(None);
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
                match self.next_cycle(engine, session, now, due)? {
                    Some(Cycle::Full { read_rules }) => {
                        self.recovery = Some(crate::auto_recovery::Recovery::new(
                            session,
                            self.config.recovery.clone(),
                            now,
                            timestamp,
                            read_rules,
                        )?);
                        self.last_full_started_ns = Some(now);
                        self.note_recovery(engine, crate::runlog::Reason::RecoveryStarted);
                    }
                    Some(Cycle::Light(start)) => {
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
                        self.last_recovery_ns = 0;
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
                    && matches!(
                        i.command.action,
                        mm_core::joint::control::Action::Post { .. }
                            | mm_core::joint::control::Action::Amend { .. }
                    )
            })
        {
            return Err("watchdog cannot submit risk-increasing commands".into());
        }
        let safety_command = engine
            .state()
            .pending_commands()
            .find(|(id, intent)| self.route_ready(intent) && engine.state().safety_sendable(*id, now))
            .map(|(id, _)| id);
        let id = engine.state().next_command_id()?;
        let work = safety_command.map_or_else(
            || engine.next_work(now, id),
            |command_id| Ok(mm_core::engine::Work::Submit { command_id }),
        )?;
        match work {
            mm_core::engine::Work::Submit { command_id } => {
                // Health may be refreshed, the intent expiry cannot.
                // Retire this unattempted command even if the route is down.
                let timeout_ns = u64::try_from(self.client.timeout().as_nanos())
                    .map_err(|_| "command timeout overflow")?;
                let checked = self.clock.now_ns()?;
                if engine.state().commands.get(&command_id)
                    .is_some_and(|intent| intent.no_delivery_window(checked, timeout_ns))
                {
                    self.withdraw_command(engine, command_id, checked, Some(timeout_ns))?;
                    return Ok(None);
                }
                if engine.state().commands.get(&command_id).is_some_and(|intent| !self.route_ready(intent)) {
                    return Ok(None);
                }
                let increases_risk = engine.state().commands.get(&command_id).is_some_and(|i| {
                    matches!(
                        i.command.action,
                        mm_core::joint::control::Action::Post { .. }
                            | mm_core::joint::control::Action::Amend { .. }
                    )
                });
                if increases_risk && crate::session::quote_read_only() {
                    self.withdraw_command(engine, command_id, checked, None)?;
                    return Ok(None);
                }
                let (timestamp, time) = if increases_risk {
                    let send_clock_ns = self.clock.now_ns()?;
                    let timestamp = crate::rest::system_wall_ms()?;
                    let time = accounting_policy.range(timestamp)?;
                    let state = engine.state();
                    let endpoint = "/fapi/v1/time";
                    let clock_covers_send = !state.authority_faults.contains_key(endpoint)
                        && state
                            .authority_sources
                            .get(endpoint)
                            .and_then(|proof| proof.request_accounting_range(send_clock_ns))
                            .is_some_and(|range| {
                                range.lower_ms <= time.lower_ms && time.upper_ms <= range.upper_ms
                            });
                    if !allow_new_risk || !watchdog_ready || !protection_ready || !clock_covers_send
                    {
                        return Ok(None);
                    }
                    (timestamp, time)
                } else {
                    (timestamp, time)
                };
                match self.start_dispatch(engine, session, command_id, time, timestamp) {
                    Ok(()) => {}
                    // Shared usage can change between selection and Attempt.
                    // Only an unadmitted command can wait for a fresh check.
                    Err(reason) if budget_refused(&reason)
                        && engine.state().commands.get(&command_id).is_some_and(|intent|
                            intent.status == mm_core::engine::CommandStatus::Prepared) => {
                        return Ok(None);
                    }
                    Err(reason) => {
                        if reason != crate::execution::WRITE_NOT_COVERED {
                            return Err(reason);
                        }
                        // Signing preparation can consume the last slack.
                        // Refresh only if a still-prepared intent can benefit.
                        let checked = self.clock.now_ns()?;
                        if let Some(intent) = engine.state().commands.get(&command_id)
                            && intent.status == mm_core::engine::CommandStatus::Prepared
                        {
                            if intent.no_delivery_window(checked, timeout_ns) {
                                self.withdraw_command(engine, command_id, checked, Some(timeout_ns))?;
                            } else {
                                self.last_recovery_ns = 0;
                            }
                        }
                    }
                }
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
                engine.apply(mm_core::engine::Event::ExpireUnsent { now_ns: at_ns })?;
                Ok(None)
            }
            mm_core::engine::Work::Withdraw { command_id } => {
                self.withdraw_command(engine, command_id, now, None)?;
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

/// Independent recovery reads in flight at once (`AsyncReads`); each is
/// still admitted by the request budget on its own. A wave's reads are
/// independent by construction, so the largest wave goes out together: the
/// light refresh's reads (`Work::Light`); a full cycle's proof
/// wave (rules, account and symbol configuration, commission, trading
/// status, order rate limits, Funding info) is smaller. A lower bound split
/// waves into sequential round trips, and the full cycle ran past
/// `maximum_cycle_ms` on every attempt (Tokyo, 2026-12-03: eleven steps
/// about 80 ms apart, 964–1039 ms).
pub(crate) const RECOVERY_READS_IN_FLIGHT: usize =
    crate::binance_request_load::reads(crate::binance_request_load::Work::Light).len();
/// The request budget refused a request before anything was recorded:
/// shared capacity or tokens exhausted, a throttle cooldown, a counter
/// update past the capacity.
pub(crate) fn budget_refused(reason: &str) -> bool {
    reason.starts_with("shared venue request capacity exceeded")
        || matches!(
        reason,
        "shared venue token capacity exceeded"
            | "venue throttle/ban cooldown active"
            | "updated counter exceeds remaining capacity"
            // A range reaching a window not yet opened: refused atomically.
            | "missing server-counter baseline for possible request window"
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
            | crate::service::QUERY_LATE
            | crate::auto_recovery::EXCHANGE_FACTS_UNAVAILABLE
            | "REST transport failed; mutation outcome unknown"
            | "recovery read worker lost"
            | "recovery cycle exceeded declared time bound"
    ) || reason.starts_with(crate::service::WS_READ_FAILED)
}

/// Detail of the `recovery_abandoned` record of a cycle the stop gave up.
pub const STOP_ABANDONED: &str = "service stopping";
/// The kind of recovery cycle `Driver::next_cycle` starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cycle {
    Full { read_rules: bool },
    Light(LightStart),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LightReason { Periodic, Booked, Conflicted, Retry }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LightStart {
    reason: LightReason,
    actual_ns: u64,
    virtual_ns: u64,
    booking: Option<u64>,
}
/// Halt latched when the configured number of consecutive recovery cycles
/// ended in `AccountChanged`: the account could not be verified for that
/// long. Like any halt it stops new risk and the kernel's exit cancels
/// resting orders; recovery keeps retrying at the capped delay, and the
/// first clean reconciliation clears it (`Session::reconcile_clears`).
pub const RECOVERY_NOT_CONVERGING_HALT: &str = "recovery_not_converging";
/// Each consecutive account change doubles the delay up to the configured cap.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct RecoveryBackoff {
    consecutive: u32,
    not_before_ns: u64,
}
impl RecoveryBackoff {
    fn ready(&self, now_ns: u64) -> bool {
        now_ns >= self.not_before_ns
    }
    fn recovered(&mut self) {
        *self = Self::default();
    }
    /// Records one more `AccountChanged` at `now_ns`; true once the count
    /// reaches the configured halt threshold.
    fn changed(&mut self, now_ns: u64, config: &Config) -> Result<bool> {
        self.consecutive = self.consecutive.saturating_add(1);
        let doublings = (self.consecutive - 1).min(u64::BITS - 1);
        let delay_ms = config.recovery.refresh_ms
            .saturating_mul(1u64 << doublings)
            .min(config.scheduling.maximum_recovery_backoff_ms);
        self.not_before_ns = now_ns
            .checked_add(delay_ms.checked_mul(1_000_000).ok_or("backoff overflow")?)
            .ok_or("backoff overflow")?;
        Ok(self.consecutive >= config.scheduling.maximum_unconverged_cycles)
    }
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

pub(crate) struct RecoveryTransport<'a> {
    accounting: mm_core::input::AccountingTimePolicy,
    proof: &'a crate::bootstrap::Proof,
    client: &'a Client,
    credentials: &'a Credentials,
    authority: &'a Authority,
    config: &'a Config,
    term: u64,
    clock: &'a Clock,
    maximum_bytes: usize,
    reads: &'a mut crate::service::AsyncReads,
    /// The ordinary command connection's IO owner, if any, and whether a
    /// connection of it is sending (`Driver::command_sending`).
    commands: Option<std::sync::Arc<crate::network::command::CommandIo>>,
    command_sending: bool,
}
impl<'a> RecoveryTransport<'a> {
    fn options(&self) -> Result<DispatchOptions<'a>> {
        let timestamp = crate::rest::system_wall_ms()?;
        self.config.dispatch_options(self.authority, self.term, self.maximum_bytes, self.accounting.range(timestamp)?, timestamp)
    }
}
impl Config {
    fn dispatch_options<'a>(
        &'a self, authority: &'a Authority, term: u64, maximum_response_bytes: usize,
        accounting_time: TimeRange, timestamp_ms: u64,
    ) -> Result<DispatchOptions<'a>> {
        Ok(DispatchOptions {
            accounting_time,
            maximum_admission_ns: self.maximum_admission_ms.checked_mul(1_000_000).ok_or("admission overflow")?,
            maximum_response_bytes,
            authority,
            owner: &self.owner,
            term,
            timestamp_ms,
        })
    }
}
impl RecoveryTransport<'_> {
    pub(crate) fn now_ns(&mut self) -> Result<u64> {
        self.clock.now_ns()
    }
    /// Emergency supervision has an independent REST route. Ordinary light
    /// reads stay on ws-fapi, including while a previous answer is pending.
    pub(crate) fn account_read(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        query: crate::rest::Query,
    ) -> Result<crate::rest::Response> {
        use crate::network::command::WsMethod;
        if self.config.emergency_only {
            return self.query(engine, binding, query, None);
        }
        let (method, params) = match query {
            crate::rest::Query::Account => (WsMethod::AccountStatus, std::collections::BTreeMap::new()),
            // The same symbol scope as the REST read (`rest::Client::query_wire`).
            crate::rest::Query::Positions => (
                WsMethod::AccountPosition,
                std::collections::BTreeMap::from([(
                    "symbol".to_string(),
                    binding.contract.identity.instrument.clone(),
                )]),
            ),
            _ => return Err("not an account snapshot read".into()),
        };
        let io = self.commands.as_ref().ok_or(crate::service::WS_READ_FAILED)?;
        let ws_in_flight = self.reads.ws_in_flight(method, &params)?;
        if !ws_in_flight && !self.command_sending {
            return Err(crate::service::WS_READ_FAILED.into());
        }
        let options = self.options()?;
        if !ws_in_flight {
            self.proof.ensure_windows(engine, options.accounting_time)?;
        }
        self.reads.poll_ws(
            engine,
            binding,
            method,
            params,
            io,
            self.client.timeout(),
            options,
            self.clock,
        )
    }
    pub(crate) fn query(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        query: crate::rest::Query,
        client_id: Option<&str>,
    ) -> Result<crate::rest::Response> {
        let (wire, private) = self.client.bound_query(binding, query, client_id)?;
        self.poll_read(engine, binding, &wire, private)
    }
    pub(crate) fn page(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        pager: &mut crate::binance_history::Pager,
    ) -> Result<Vec<serde_json::Value>> {
        let response = self.poll_read(engine, binding, &pager.request()?, true)?;
        pager.accept(&response)
    }
    pub(crate) fn funding_page(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        pager: &mut crate::binance_history::FundingPager,
    ) -> Result<()> {
        let response = self.poll_read(engine, binding, &pager.request()?, false)?;
        pager.accept(&response).map(|_| ())
    }
}

impl RecoveryTransport<'_> {
    fn poll_read(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        wire: &crate::execution::WireRequest,
        private: bool,
    ) -> Result<crate::rest::Response> {
        let options = self.options()?;
        if self.reads.needs_admission(wire)? {
            self.proof.ensure_windows(engine, options.accounting_time)?;
        }
        self.reads.poll(engine, binding, wire, private, self.client, self.credentials, options, self.clock, None)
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
             operator may release it offline: clear-halt request-cooldown --config <config> \
             --blocked-until-ms {blocked_until_server_ms} --note <text>"
        ));
    }
    Ok(())
}
