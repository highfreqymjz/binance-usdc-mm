//! Periodic re-measurement of the venue's server clock while execution runs
//! (Binance `GET /fapi/v1/time`).
//!
//! The driver first measures through durable request admission before it
//! opens the stream/signed-request gate. A host clock can drift or step later.
//! The clock monitor schedules periodic measurements: the
//! request is admitted through the request budget like any other service
//! read, and none is sent while a rate-limit cooldown may still hold. When
//! the offset leaves `server_uncertainty_ms`, or a signed request would fall
//! outside `recvWindow`, or `MAXIMUM_CLOCK_CHECK_FAILURES` measurements in a
//! row fail, the kernel latches `SERVER_CLOCK_HALT` (`Event::Trip`): no new
//! risk, resting orders withdrawn by the emergency plan, a halt alert.
//!
//! Recovery: the halt is never cleared in the run that latched it, whatever
//! later measurements say. After a restart the driver measures again before
//! it opens the request gate (refusing while the offset is out of bounds),
//! and the first complete reconciliation of that run clears the halt
//! (`Session::set_clear_clock_halt_on_reconcile`).
use crate::{Result, rest::Response};
use mm_core::engine::{Engine, Event};
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

/// Core halt latched when the venue clock offset is out of bounds or unverified.
pub(crate) const SERVER_CLOCK_HALT: &str = "server_clock_offset";
/// Interval of the existing clock evidence refresh contract.
const CLOCK_CHECK_INTERVAL_MS: u64 = 300_000;
/// Measurements failing in a row (transport, HTTP or admission) after which
/// the offset counts as unverified.
pub(crate) const MAXIMUM_CLOCK_CHECK_FAILURES: u32 = 3;
/// Delay before measuring again after a failed measurement. The proof still
/// held stays valid for one interval; waiting a whole interval per failure
/// left a restarted Trader without streams for five minutes after one slow
/// first TLS round trip on Tokyo Live.
pub(crate) const CLOCK_CHECK_RETRY_MS: u64 = 2_000;

/// One server-time response and the local wall times around it.
pub(crate) struct Measured {
    pub response: Response,
    pub sent_ms: u64,
    pub received_ms: u64,
    pub request_started_ns: u64,
    pub receive_ns: u64,
    /// Local UTC wall time sampled after receive_ns. This is a conservative
    /// paired upper anchor for mapping an absolute economic deadline.
    pub anchor_wall_ns: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Within bounds: the `server - local` offset interval.
    Within((i64, i64)),
    /// The halt is latched (or already was), with the reason.
    Tripped(String),
    /// This measurement failed; fewer than the limit in a row.
    Failed(String),
}

struct Inflight {
    id: u64,
    receiver: mpsc::Receiver<Result<Measured>>,
    deadline: Instant,
    retired: bool,
}

pub(crate) struct ClockCheck {
    interval: Duration,
    uncertainty_ms: u64,
    next_due: Instant,
    failures: u32,
    inflight: Option<Inflight>,
    timeout: Duration,
    admission: Duration,
    validity_ns: u64,
    minimum_request_ns: u64,
    tripped: bool,
}
impl ClockCheck {
    /// Schedule a measurement an interval after `now`; a new driver calls
    /// `request_now` to acquire its initial clock proof immediately.
    pub(crate) fn new(
        uncertainty_ms: u64,
        timeout_ms: u64,
        admission_ms: u64,
        now: Instant,
    ) -> Result<Self> {
        if timeout_ms == 0 || admission_ms < timeout_ms {
            return Err(
                "clock timeout must be positive and admission must cover timeout".into(),
            );
        }
        let interval = Duration::from_millis(CLOCK_CHECK_INTERVAL_MS);
        let validity_ns = CLOCK_CHECK_INTERVAL_MS
            .checked_add(admission_ms)
            .and_then(|v| v.checked_add(timeout_ms))
            .and_then(|v| v.checked_mul(1_000_000))
            .ok_or("clock proof validity overflow")?;
        Ok(Self {
            interval,
            uncertainty_ms,
            next_due: now.checked_add(interval).ok_or("clock interval overflow")?,
            failures: 0,
            inflight: None,
            timeout: Duration::from_millis(timeout_ms),
            admission: Duration::from_millis(admission_ms),
            validity_ns,
            minimum_request_ns: 0,
            tripped: false,
        })
    }
    /// Whether this run latched the halt.
    pub(crate) fn tripped(&self) -> bool {
        self.tripped
    }
    pub(crate) fn request_now(&mut self, now: Instant) {
        self.next_due = now;
    }
    fn schedule_before_expiry(&mut self, sampled: Instant, now_ns: u64, valid_until_ns: u64) -> Result<()> {
        let remaining = Duration::from_nanos(valid_until_ns.saturating_sub(now_ns));
        let dispatch = remaining.saturating_sub(self.admission).saturating_sub(self.timeout);
        let latest_start = sampled.checked_add(dispatch).ok_or("clock refresh deadline overflow")?;
        self.next_due = latest_start;
        Ok(())
    }
    /// Starts a measurement when one is due: none in flight, the interval
    /// passed, and no recorded rate-limit cooldown may still hold at
    /// `wall_ms` (venue time within `uncertainty_ms` of it). `admit` books
    /// the request in the request budget and returns its expiring ticket;
    /// `send` runs on its own thread.
    pub(crate) fn start(
        &mut self,
        engine: &mut Engine,
        now: Instant,
        wall_ms: u64,
        admit: impl FnOnce(&mut Engine) -> Result<crate::broker::Ticket>,
        send: impl FnOnce() -> Result<Measured> + Send + 'static,
    ) -> Result<Option<Outcome>> {
        if self.inflight.is_some() || now < self.next_due {
            return Ok(None);
        }
        let blocked = engine.state().requests.budget.blocked_until_ms;
        if blocked > 0 && blocked.saturating_add(self.uncertainty_ms) >= wall_ms {
            return Ok(None);
        }
        self.next_due = now
            .checked_add(self.interval)
            .ok_or("clock interval overflow")?;
        let ticket = match admit(engine) {
            Ok(ticket) => ticket,
            Err(reason) => {
                return self
                    .fail(engine, format!("clock check not admitted: {reason}"))
                    .map(Some);
            }
        };
        // ServiceAttempt may evolve to grouped bookkeeping; the producer
        // cannot start until its reservation and prior facts are durable.
        engine.commit_pending()?;
        let permit_deadline = now
            .checked_add(self.admission)
            .ok_or("clock permit overflow")?
            .min(ticket.expires);
        let id = ticket.id;
        let deadline = permit_deadline
            .checked_add(self.timeout)
            .ok_or("clock completion overflow")?;
        let (tx, rx) = mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("clock-check".into())
            .spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                let result = if Instant::now() >= permit_deadline {
                    Err("clock request permit expired before dispatch".into())
                } else {
                    send()
                };
                let _ = tx.send(result);
            });
        if spawned.is_err() {
            engine.apply(Event::ServiceResult {
                id,
                evidence_hash: None,
            })?;
            return self
                .fail(engine, "clock check worker could not start".into())
                .map(Some);
        }
        self.inflight = Some(Inflight {
            id,
            receiver: rx,
            deadline,
            retired: false,
        });
        Ok(None)
    }
    /// Forget an old connection/clock epoch without freeing a worker slot.
    /// An already running HTTP read may finish, but cannot restore authority.
    pub(crate) fn invalidate(&mut self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.minimum_request_ns = self.minimum_request_ns.max(now_ns);
        if let Some(pending) = &mut self.inflight
            && !pending.retired
        {
            if engine.state().services.contains_key(&pending.id) {
                engine.apply(Event::ServiceResult {
                    id: pending.id,
                    evidence_hash: None,
                })?;
            }
            pending.retired = true;
        }
        engine.apply(Event::AuthorityUnavailable {
            endpoint: "/fapi/v1/time".into(),
            reason: "clock request epoch invalidated".into(),
            now_ns: now_ns.max(engine.state().clock_ns),
        })?;
        self.next_due = Instant::now();
        Ok(())
    }
    /// Persist exact response/timing before counters, completion or authority.
    /// Processing time judges expiry only; it never replaces receive time.
    pub(crate) fn poll(
        &mut self,
        engine: &mut Engine,
        now: impl FnOnce() -> Result<u64>,
    ) -> Result<Option<Outcome>> {
        let Some(pending) = &mut self.inflight else {
            return Ok(None);
        };
        let result = match pending.receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                if !pending.retired && Instant::now() >= pending.deadline {
                    if engine.state().services.contains_key(&pending.id) {
                        engine.apply(Event::ServiceResult {
                            id: pending.id,
                            evidence_hash: None,
                        })?;
                    }
                    pending.retired = true;
                    return self
                        .fail(engine, "clock worker exceeded completion deadline".into())
                        .map(Some);
                }
                return Ok(None);
            }
            Err(mpsc::TryRecvError::Disconnected) => Err("clock check worker lost".into()),
        };
        let pending = self.inflight.take().ok_or("clock request disappeared")?;
        let id = pending.id;
        let measured = match result {
            Ok(measured) => measured,
            Err(reason) => {
                if pending.retired {
                    return Ok(Some(Outcome::Failed(format!(
                        "discarded invalidated clock worker: {reason}"
                    ))));
                }
                if !pending.retired && engine.state().services.contains_key(&id) {
                    engine.apply(Event::ServiceResult {
                        id,
                        evidence_hash: None,
                    })?;
                }
                return self
                    .fail(engine, format!("server time query failed: {reason}"))
                    .map(Some);
            }
        };
        let response = &measured.response;
        let raw = serde_json::to_string(&serde_json::json!({
            "endpoint": "/fapi/v1/time",
            "response": response,
            "request_started_ns": measured.request_started_ns,
            "receive_ns": measured.receive_ns,
            "sent_ms": measured.sent_ms,
            "received_ms": measured.received_ms,
            "anchor_wall_ns": measured.anchor_wall_ns,
            "validity_ns": self.validity_ns,
        }))
        .map_err(|e| e.to_string())?;
        engine.apply(Event::ServiceResponse { id, raw: raw.into() })?;
        engine.commit_pending()?;
        if pending.retired {
            return Ok(Some(Outcome::Failed(
                "discarded clock response from an invalidated request".into(),
            )));
        }
        // Sample after dequeuing and durability: sampling before try_recv can
        // race a new arrival and falsely label its genuine receipt as future.
        let sampled = Instant::now();
        let now_ns = now()?;
        let valid_until = measured.request_started_ns.checked_add(self.validity_ns);
        let usable = response.status == 200
            && response.complete
            && measured.request_started_ns >= self.minimum_request_ns
            && measured.receive_ns >= measured.request_started_ns
            && measured.receive_ns <= now_ns
            && measured
                .received_ms
                .checked_mul(1_000_000)
                .is_some_and(|wall| measured.anchor_wall_ns >= wall)
            && valid_until.is_some_and(|until| until > now_ns)
            && Instant::now() < pending.deadline;
        // Preserve raw bytes before deriving the measured server interval.
        if let (Some(lower_ms), Some(upper_ms)) = (
            measured.sent_ms.checked_sub(self.uncertainty_ms),
            measured.received_ms.checked_add(self.uncertainty_ms),
        ) && lower_ms <= upper_ms
        {
            crate::execution::record_usage(
                engine,
                response,
                mm_core::request_budget::TimeRange { lower_ms, upper_ms },
                Some(format!("service/{id}")),
            )?;
        }
        if engine.state().services.contains_key(&id) {
            engine.apply(Event::ServiceResult {
                id,
                evidence_hash: usable.then(|| crate::hash(&response.body)),
            })?;
        }
        if !usable {
            return self
                .fail(
                    engine,
                    "clock response incomplete, expired or outside its causal interval".into(),
                )
                .map(Some);
        }
        let offset = match crate::rest::binance_clock_offset(
            measured.sent_ms,
            measured.received_ms,
            &response.body,
        ) {
            Ok(offset) => offset,
            Err(reason) => return self.fail(engine, reason).map(Some),
        };
        // A second official reader may have committed a newer measurement
        // while this response waited. Preserve its raw evidence, without
        // replacing the newer endpoint proof or restamping this receipt.
        if engine
            .state()
            .authority_sources
            .get("/fapi/v1/time")
            .is_some_and(|old| old.receive_ns >= measured.receive_ns)
        {
            return Ok(Some(Outcome::Failed(
                "clock response superseded by a newer receipt".into(),
            )));
        }
        // A round trip wider than the bound cannot show the offset inside
        // it, nor outside: the measurement failed, it is not evidence of a
        // clock out of bounds. Only an interval wholly outside the bound is.
        if crate::rest::check_binance_clock(offset, self.uncertainty_ms).is_err()
            && !crate::rest::binance_clock_outside(offset, self.uncertainty_ms)?
        {
            return self
                .fail(
                    engine,
                    format!(
                        "server clock offset {}..{} ms inconclusive: round trip wider than \
                         server_uncertainty_ms {}",
                        offset.0, offset.1, self.uncertainty_ms
                    ),
                )
                .map(Some);
        }
        let observation = clock_observation(
            &engine.state().config.contract, &response.body, measured.receive_ns,
            measured.request_started_ns, measured.anchor_wall_ns, valid_until, offset,
            self.uncertainty_ms, self.admission, self.timeout,
        )?;
        engine.apply(Event::AuthorityObservation(observation))?;
        self.failures = 0;
        match crate::rest::check_binance_clock(offset, self.uncertainty_ms) {
            Ok(()) => {
                self.schedule_before_expiry(sampled, now_ns, valid_until.ok_or("clock validity overflow")?)?;
                Ok(Some(Outcome::Within(offset)))
            }
            Err(reason) => self.trip(engine, reason).map(Some),
        }
    }
    fn fail(&mut self, engine: &mut Engine, reason: String) -> Result<Outcome> {
        engine.apply(Event::AuthorityUnavailable {
            endpoint: "/fapi/v1/time".into(),
            reason: reason.clone(),
            now_ns: engine.state().clock_ns,
        })?;
        self.failures = self.failures.saturating_add(1);
        self.next_due = self.next_due.min(
            Instant::now()
                .checked_add(Duration::from_millis(CLOCK_CHECK_RETRY_MS))
                .ok_or("clock retry overflow")?,
        );
        if self.failures >= MAXIMUM_CLOCK_CHECK_FAILURES {
            return self.trip(
                engine,
                format!(
                    "server clock offset unverified after {} failed measurements: {reason}",
                    self.failures
                ),
            );
        }
        Ok(Outcome::Failed(reason))
    }
    fn trip(&mut self, engine: &mut Engine, reason: String) -> Result<Outcome> {
        self.tripped = true;
        if !engine.state().halted.contains(SERVER_CLOCK_HALT) {
            engine.apply(Event::Trip {
                reason: SERVER_CLOCK_HALT.into(),
            })?;
        }
        Ok(Outcome::Tripped(reason))
    }
}

/// The venue clock proof of one measured `/fapi/v1/time` round trip: the
/// server time inside [sent, received] gives the offset interval; the
/// accounting-time policy is granted only when that interval lies within
/// `uncertainty_ms` (`rest::check_binance_clock`). `wall_time_ns` is the
/// wall clock anchored at the receipt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn clock_observation(
    contract: &mm_core::contracts::Contract,
    body: &[u8],
    receive_ns: u64,
    request_started_ns: u64,
    anchor_wall_ns: u64,
    valid_until_ns: Option<u64>,
    offset: (i64, i64),
    uncertainty_ms: u64,
    admission: Duration,
    timeout: Duration,
) -> Result<mm_core::input::AuthorityObservation> {
    Ok(mm_core::input::AuthorityObservation {
        endpoint: "/fapi/v1/time".into(),
        evidence_hash: crate::hash(body),
        contract_sha256: mm_core::joint::controller::fingerprint(contract)?,
        receive_ns,
        request_started_ns: Some(request_started_ns),
        wall_time_ns: Some(anchor_wall_ns),
        valid_until_ns,
        clock_offset_ms: Some(offset),
        accounting_time_policy: crate::rest::check_binance_clock(offset, uncertainty_ms)
            .is_ok()
            .then_some(mm_core::input::AccountingTimePolicy {
                uncertainty_ms,
                admission_ms: u64::try_from(admission.as_millis())
                    .map_err(|_| "clock admission overflow")?,
                timeout_ms: u64::try_from(timeout.as_millis())
                    .map_err(|_| "clock timeout overflow")?,
            }),
        rate_limits: Default::default(),
        max_open_orders: None,
    })
}
