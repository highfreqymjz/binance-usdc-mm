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
    public_route_count: u64,
    recovery: Option<crate::auto_recovery::Recovery>,
    /// The light refresh in progress (`recovery.light`).
    refresh: Option<crate::auto_recovery::Refresh>,
    /// With light refreshes: a full cycle is needed before the next light
    /// refresh (start of the run, a light refresh's escalation, a failed or
    /// unconverged cycle). Cleared by a recovered full cycle.
    full_required: bool,
    /// Regular cadence and actual starts charged to recovery request windows.
    last_full_started_ns: Option<u64>,
    full_starts: std::collections::VecDeque<u64>,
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
            // The claimant (a watchdog takeover) loaded its state after
            // taking the term, without renewing: a long load let the lease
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
            // Compare against the pre-load record under the publication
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
            public_route_count: u64::try_from(binding.venue.public_websocket_routes(
                &binding.contract.identity.instrument,
            )?.len()).map_err(|_| "public route count overflow")?,
            recovery: None,
            refresh: None,
            full_required: true,
            last_full_started_ns: None,
            full_starts: std::collections::VecDeque::new(),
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
                } else if let Err(reason) = crate::service::check_response_authority(
                    &self.authority, &self.config.owner, self.term, &self.clock,
                ) {
                    // A consumed answer may tighten restrictions, but must
                    // never clear Unknown or a cooldown under a stale lease.
                    crate::execution::record_restrictions(engine, raw)?;
                    if !crate::service::renewal_contention(&reason) {
                        return Err(reason);
                    }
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
                // A rejected observation leaves the command to reconciliation.
                // A failed account publication must stop this writer.
                if let Err(reason) = engine.apply(mm_core::engine::Event::Receipt(receipt)) {
                    self.runlog.emit(crate::runlog::Event::new(crate::runlog::Category::Command, crate::runlog::Reason::CommandIdentityUnbooked)
                        .command(command_id).detail(&format!("identity check not booked: {reason}")));
                    engine.commit_pending().map_err(|_| reason)?;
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
            let authority = self.authority.clone();
            let owner = self.config.owner.clone();
            let term = self.term;
            if let Err(reason) = self.identity_workers.dispatch(move || {
                let answer = match worker_io.send_read(write, &authority, &owner, term, || {
                    if std::time::Instant::now() >= until {
                        return Err("identity check expired before socket handoff".into());
                    }
                    Ok(())
                }) {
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
            }
            if matches!(&event, CommandEvent::ErrorResponse { .. } | CommandEvent::Throttled { .. }
                | CommandEvent::SessionRestriction { .. })
            {
                let raw = crate::command_link::response_of(Some(event))?;
                crate::execution::record_restrictions(engine, &raw)?;
            }
        }
        if self.command_sending.is_some() && io.halted() {
            self.command_sending = None;
            self.runlog.emit(Event::new(Category::Connection, Reason::CommandConnectionEnded)
                .detail("command channel halted"));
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
        // Expiry is independent of dispatch permission and worker availability.
        let result = (|| -> Result<Option<Outcome>> {
            if let Some(trip) = check.expire_if_due(engine, now)? {
                return Ok(Some(trip));
            }
            let done = check.poll(engine, &self.clock)?;
            let current = Instant::now();
            if let Some(trip) = check.expire_if_due(engine, current)? {
                return Ok(Some(trip));
            }
            match done {
                Some(outcome) => Ok(Some(outcome)),
                None if allow_start => check.start(
                    engine,
                    current,
                    wall_ms,
                    |engine| self.admit_stream(engine, Kind::QueryWeighted { weight: 1 }),
                    &self.client,
                    &self.clock,
                ),
                None => Ok(None),
            }
        })();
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
        let state = engine.state();
        let endpoint = "/fapi/v1/time";
        session.set_clear_clock_halt_on_reconcile(
            result.is_ok() && self.initial_clock_verified && !check.tripped()
                && !state.authority_faults.contains_key(endpoint)
                && self.clock.now_ns().is_ok_and(|ns| state.authority_sources.get(endpoint)
                    .and_then(|proof| proof.request_accounting_range(ns)).is_some()),
        );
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
            // An inline WS refusal has no network completion to wake us.
            if let Some(waker) = &self.waker { waker.wake(); }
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
    /// Validate both independently durable attempts on one committed cut.
    /// Between the socket writes no Core fact can change. A Sent event only
    /// stamps delivery; it changes neither exposure nor the request charge.
    /// Publishing it between frames would let a fast ACK systematically win
    /// the peer race. The channel still checks for that ACK under its lock.
    pub(crate) fn finish_mutation_turn(&mut self, engine: &mut Engine, session: &Session) -> Result<()> {
        self.dispatch_paused = false;
        self.revalidate_pending(engine, session)?;
        let Some(first) = &mut self.dispatch else { return Ok(()) };
        if let Some(next) = &mut self.staged_leg {
            let clock = &self.clock;
            if let Some(reason) = next.revalidate(engine, |_| clock.now_ns())? {
                use crate::runlog::{Category, Event, Reason};
                self.runlog.emit(Event::new(Category::Command, Reason::CommandRevokedAfterAttempt)
                    .command(next.command_id()).state_sequence(engine.state().sequence).detail(&reason));
            }
        }
        if !first.resume() { return Ok(()) }
        if let Some(peer) = first.ws_handoff()
            && let Some(mut next) = self.staged_leg.take()
        {
            next.bind_peer(Some(peer));
            self.hold.bind(&next);
            next.resume();
            // Both liabilities are already in the durable account image.
            // A crash at either handoff requires reconciliation, never retry.
            first.record_sent(engine)?;
            next.record_sent(engine)?;
            self.sent_leg = self.dispatch.replace(next);
        } else {
            first.record_sent(engine)?;
        }
        if let Some(waker) = &self.waker { waker.wake(); }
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
    fn next_safety_command(&self, state: &mm_core::engine::State, now: u64) -> Option<u64> {
        state.pending_commands()
            .find(|(id, intent)| self.route_ready(intent) && state.safety_sendable(*id, now))
            .map(|(id, _)| id)
    }

    fn expire_unsent(&self, engine: &mut Engine, now: u64) -> Result<()> {
        use crate::runlog::{Category, Event, Reason};
        use mm_core::engine::CommandStatus;
        let expired = engine.state().pending_commands().filter_map(|(id, i)| {
            (matches!(i.status, CommandStatus::Waiting | CommandStatus::Prepared)
                && now >= i.expires_ns).then_some((id, i.expires_ns))
        }).collect::<Vec<_>>();
        let sequence = engine.apply(mm_core::engine::Event::ExpireUnsent { now_ns: now })?;
        for (id, deadline) in expired {
            self.runlog.emit(Event::new(Category::Command, Reason::CommandWithdrawnBeforeAttempt)
                .command(id).wal_seq(sequence).state_sequence(engine.state().sequence)
                .value("expired_by_ns", now - deadline).detail("expired before Attempt"));
        }
        if let Some(waker) = &self.waker { waker.wake(); }
        Ok(())
    }

    fn safe_exit(
        &mut self,
        engine: &mut Engine,
        session: &Session,
        now: u64,
        time: TimeRange,
        timestamp: u64,
    ) -> Result<bool> {
        if let Some(command_id) = self.next_safety_command(engine.state(), now) {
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
            self.expire_unsent(engine, now)?;
            return Ok(true);
        }
        self.plan_exit(engine, now)
    }
    pub fn mutation_inflight(&self) -> bool {
        self.dispatch.is_some() || self.sent_leg.is_some() || self.protection.write_pending()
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
    /// A worker needs its entire setup, not just its first permit. This
    /// read-only hint never replaces durable admission for each wire action.
    pub(crate) fn stream_gates(&self, state: &mm_core::engine::State) -> (bool, bool) {
        let requests = &state.requests;
        let budget = &requests.budget;
        if self.bootstrap_proof.is_none() || !budget.ready { return (false, false); }
        let range = self.accounting_policy(state)
            .and_then(|policy| policy.range(crate::rest::system_wall_ms()?))
            .and_then(|time| time.admitted(budget.latest_server_lower_ms));
        let Ok(time) = range else { return (false, false) };
        if time.lower_ms < budget.blocked_until_ms { return (false, false); }
        let Some(connect) = requests.command_costs.get(Kind::WsConnect.cost_key()) else {
            return (false, false);
        };
        let ready = |kind: Kind, links: u64| {
            let Some(setup) = requests.command_costs.get(kind.cost_key()) else { return false };
            if links == 0 || setup.is_empty() || connect.is_empty() { return false; }
            connect.keys().chain(setup.keys().filter(|key| !connect.contains_key(*key))).all(|key| {
                let Some(cost) = connect.get(key).copied().unwrap_or(0).checked_mul(links)
                    .and_then(|n| n.checked_add(setup.get(key).copied().unwrap_or(0)))
                else { return false };
                let Some(limit) = budget.limits.get(key) else { return false };
                let Some(windows) = budget.usage.get(key) else { return false };
                budget.window_starts(key, time).is_ok_and(|mut starts| starts.all(|start| {
                    windows.get(&start).and_then(|u| u.upper_bound().ok())
                        .and_then(|used| used.checked_add(cost))
                        .is_some_and(|total| total <= limit.capacity)
                }))
            })
        };
        (ready(Kind::PublicRead, self.public_route_count),
            self.initial_clock_verified && ready(Kind::ListenKey, 1))
    }
    pub fn quiescent(&self) -> bool {
        !self.mutation_inflight()
    }
}

/// Independent recovery reads in flight at once (`AsyncReads`); each is
/// still admitted by the request budget on its own. A wave's reads are
/// independent by construction, so the largest wave goes out together: the
/// full opening wave includes instrument rules when they are due.
/// The in-flight capacity does not grant quota or extend any deadline.
pub(crate) const RECOVERY_READS_IN_FLIGHT:usize={
    let light=crate::binance_request_load::reads(crate::binance_request_load::Work::Light).len();
    let opening=crate::auto_recovery::MAX_OPENING_READS;
    if light>opening{light}else{opening}
};
pub(crate) use mm_core::request_budget::budget_refused;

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
            | crate::service::READ_ADMISSION_EXPIRED
            | crate::auto_recovery::EXCHANGE_FACTS_UNAVAILABLE
            | crate::auto_recovery::CYCLE_EXPIRED
            | "REST transport failed; mutation outcome unknown"
            | "recovery read worker lost"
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
    /// While set, a read that is not in flight is not started and counts as
    /// pending; an answer that has arrived is still collected. A cycle past
    /// its time bound takes what is already in and starts no new wait
    /// (`auto_recovery::Policy::cycle_expired`); the caller clears it in
    /// the same step.
    pub(crate) fn collect_only(&mut self, collect_only: bool) {
        self.reads.set_collect_only(collect_only);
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
        if !ws_in_flight && self.reads.collect_only() {
            return Err(crate::service::READ_PENDING.into());
        }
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
            if self.reads.collect_only() {
                return Err(crate::service::READ_PENDING.into());
            }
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

mod cycles;
mod dispatch;
mod protection;
mod tick;
