//! Periodic re-measurement of the venue's server clock while execution runs
//! (Binance `GET /fapi/v1/time`).
//!
//! The driver first measures through durable request admission before it
//! opens the stream/signed-request gate. A host clock can drift or step later.
//!
//! Calibration, not configuration (closeout contract §3.5): one round trip
//! brackets the server time between the local send and receive, giving the
//! offset interval `[lower, upper]`; the proof's uncertainty is that
//! interval's largest magnitude, one millisecond of resolution, and the most
//! the local clock can slew over the proof's life (`CLOCK_SLEW_PPM`). The
//! proof lives while that slew stays within the round trip it was measured
//! with and leaves signed requests inside `recvWindow`; the next measurement
//! is due before it expires. When a signed request would fall outside
//! `recvWindow`, or the proof expires without a successful measurement, the
//! kernel latches `SERVER_CLOCK_HALT` (`Event::Trip`): no new risk, resting
//! orders withdrawn by the emergency plan, a halt alert.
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
// The fastest the local clock can move against true time: the Linux
// kernel bounds the frequency correction a disciplined clock is slewed at
// to `MAXFREQ`, 500 ppm (`include/linux/timex.h`). A clock moving faster
// (a step) is caught by the next measurement before the proof expires.
use mm_core::input::CLOCK_SLEW_PPM;

/// The calibration of one measured offset interval (ms, server − local):
/// the accounting uncertainty and the proof's life from its request start
/// (ms). The life is how long the slew takes to reach the round trip's own
/// width (re-measuring is the cheaper evidence after that) and to reach the
/// nearer `recvWindow` edge; never shorter than one millisecond.
pub(crate) fn calibrate(offset: (i64, i64)) -> Result<(u64, u64)> {
    let (lower, upper) = offset;
    if lower > upper {
        return Err("inverted server clock offset interval".into());
    }
    let width = upper.abs_diff(lower).checked_add(1).ok_or("clock width overflow")?;
    let ahead = lower.saturating_add(crate::rest::BINANCE_AHEAD_MS).saturating_sub(1);
    let behind = i64::try_from(crate::rest::BINANCE_RECV_WINDOW_MS).map_err(|_| "overflow")?
        .saturating_sub(upper).saturating_sub(1);
    let edge = u64::try_from(ahead.min(behind)).map_err(|_| "clock offset outside recvWindow")?;
    let slew_ms = width.min(edge).max(1);
    let life_ms = slew_ms.saturating_mul(1_000_000) / CLOCK_SLEW_PPM;
    let magnitude = lower.unsigned_abs().max(upper.unsigned_abs());
    let uncertainty_ms = magnitude.saturating_add(1).saturating_add(slew_ms);
    Ok((uncertainty_ms, life_ms.max(1)))
}

/// The current calibrated uncertainty of the venue clock (ms): the live
/// proof's, or else the widest offset any request the venue accepts implies
/// (`recvWindow`), the bound before a calibration exists.
pub(crate) fn uncertainty_ms(state: &mm_core::engine::State) -> u64 {
    state.authority_sources.get("/fapi/v1/time")
        .filter(|proof| proof.valid_until_ns.is_some_and(|until| state.clock_ns < until))
        .and_then(|proof| proof.accounting_time_policy)
        .map_or(crate::rest::BINANCE_RECV_WINDOW_MS, |policy| policy.uncertainty_ms)
}

/// One server-time response and the local wall times around it.
struct Measured {
    response: Response,
    sent_ms: u64,
    received_ms: u64,
    request_started_ns: u64,
    receive_ns: u64,
    /// Local UTC wall time sampled after receive_ns. This is a conservative
    /// paired upper anchor for mapping an absolute economic deadline.
    anchor_wall_ns: u64,
}

fn measure(client: &crate::rest::Client, clock: &crate::driver::Clock) -> Result<Measured> {
    let request_started_ns = clock.now_ns()?;
    let (response, sent_ms, received_ms) = client.binance_server_time()?;
    let receive_ns = clock.now_ns()?;
    // Sample UTC after monotonic receipt so a pause can only widen the bound.
    let anchor_wall_ns = crate::rest::system_wall_ms()?
        .checked_mul(1_000_000)
        .ok_or("clock anchor wall overflow")?;
    Ok(Measured { response, sent_ms, received_ms, request_started_ns, receive_ns, anchor_wall_ns })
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
    next_due: Instant,
    inflight: Option<Inflight>,
    timeout: Duration,
    admission: Duration,
    /// When the last accepted proof expires (`calibrate`); the halt latches
    /// if no measurement has replaced it by then.
    proof_expires: Option<Instant>,
    minimum_request_ns: u64,
    tripped: bool,
}
impl ClockCheck {
    /// The initial proof is due immediately. Refresh each proof before expiry.
    pub(crate) fn new(timeout_ms: u64, admission_ms: u64, now: Instant) -> Result<Self> {
        if timeout_ms == 0 || admission_ms < timeout_ms {
            return Err(
                "clock timeout must be positive and admission must cover timeout".into(),
            );
        }
        Ok(Self {
            next_due: now,
            inflight: None,
            timeout: Duration::from_millis(timeout_ms),
            admission: Duration::from_millis(admission_ms),
            proof_expires: None,
            minimum_request_ns: 0,
            tripped: false,
        })
    }
    /// Whether this run latched the halt.
    pub(crate) fn tripped(&self) -> bool {
        self.tripped
    }
    pub(crate) fn expire_if_due(&mut self, engine: &mut Engine, now: Instant) -> Result<Option<Outcome>> {
        if !self.tripped && self.proof_expires.is_some_and(|expires| now >= expires) {
            return self.trip(engine,
                "server clock evidence expired without a successful measurement".into()).map(Some);
        }
        Ok(None)
    }

    fn schedule_before_expiry(&mut self, sampled: Instant, now_ns: u64, valid_until_ns: u64) -> Result<()> {
        let remaining = Duration::from_nanos(valid_until_ns.saturating_sub(now_ns));
        // The previous schedule left exactly one permit plus one transport.
        // A failed read waits another admission interval before retrying.
        // Reserve both reads and that wait, without extending the proof.
        let attempt = self.admission.saturating_add(self.timeout);
        let reserve = attempt.saturating_add(self.admission).saturating_add(attempt);
        // A delayed event loop must not consume the entire retry allowance.
        // Start no later than the midpoint, preserving the original expiry.
        let dispatch = remaining.saturating_sub(reserve).min(remaining / 2);
        let latest_start = sampled.checked_add(dispatch).ok_or("clock refresh deadline overflow")?;
        self.next_due = latest_start;
        self.proof_expires = Some(sampled.checked_add(remaining).ok_or("clock expiry overflow")?);
        Ok(())
    }
    /// Starts a measurement when one is due: none in flight, the proof's
    /// refresh time reached, and no recorded rate-limit cooldown may still
    /// hold at `wall_ms` (venue time within the calibrated uncertainty of
    /// it). A proof that expired unreplaced latches the halt. `admit` books
    /// the request in the request budget and returns its expiring ticket;
    /// the measurement runs on its own thread.
    pub(crate) fn start(
        &mut self,
        engine: &mut Engine,
        now: Instant,
        wall_ms: u64,
        admit: impl FnOnce(&mut Engine) -> Result<crate::broker::Ticket>,
        client: &crate::rest::Client,
        clock: &crate::driver::Clock,
    ) -> Result<Option<Outcome>> {
        if let Some(trip) = self.expire_if_due(engine, now)? {
            return Ok(Some(trip));
        }
        if self.inflight.is_some() || now < self.next_due {
            return Ok(None);
        }
        let blocked = engine.state().requests.budget.blocked_until_ms;
        if blocked > 0 && blocked.saturating_add(uncertainty_ms(engine.state())) >= wall_ms {
            return Ok(None);
        }
        // Until this request completes or fails; then the proof schedules
        // the next, or a failure retries one admission later.
        self.next_due = now
            .checked_add(self.admission)
            .and_then(|due| due.checked_add(self.timeout))
            .ok_or("clock deadline overflow")?;
        let ticket = match admit(engine) {
            Ok(ticket) => ticket,
            Err(reason) if crate::driver::budget_refused(&reason) => {
                // No measurement was attempted. Keep the previous proof
                // until its actual expiry and retry at the next admission.
                self.schedule_retry(now)?;
                return Ok(None);
            }
            Err(reason) => {
                return self
                    .fail(engine, format!("clock check not admitted: {reason}"))
                    .map(Some);
            }
        };
        // Driver::admit_stream commits the attempt before issuing the ticket.
        let permit_deadline = now
            .checked_add(self.admission)
            .ok_or("clock permit overflow")?
            .min(ticket.expires);
        let id = ticket.id;
        let deadline = permit_deadline
            .checked_add(self.timeout)
            .ok_or("clock completion overflow")?;
        let client = client.clone();
        let clock = clock.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("clock-check".into())
            .spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                let result = if Instant::now() >= permit_deadline {
                    Err("clock request permit expired before dispatch".into())
                } else {
                    measure(&client, &clock)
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
        clock: &crate::driver::Clock,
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
        }))
        .map_err(|e| e.to_string())?;
        engine.apply(Event::ServiceResponse { id, raw: raw.into() })?;
        engine.commit_pending()?;
        // Sample after dequeuing and durability: sampling before try_recv can
        // race a new arrival and falsely label its genuine receipt as future.
        let sampled = Instant::now();
        let now_ns = clock.now_ns()?;
        let offset = crate::rest::binance_clock_offset(measured.sent_ms, measured.received_ms, &response.body);
        let calibration = offset.as_ref().ok()
            .filter(|offset| crate::rest::check_binance_clock(**offset).is_ok())
            .map(|offset| calibrate(*offset)).transpose()?;
        let valid_until = calibration.and_then(|(_, life_ms)| life_ms.checked_mul(1_000_000))
            .and_then(|life| measured.request_started_ns.checked_add(life));
        let usable = response.status == 200
            && response.complete
            && measured.request_started_ns >= self.minimum_request_ns
            && measured.receive_ns >= measured.request_started_ns
            && measured.receive_ns <= now_ns
            && measured
                .received_ms
                .checked_mul(1_000_000)
                .is_some_and(|wall| measured.anchor_wall_ns >= wall)
            && valid_until.is_none_or(|until| until > now_ns)
            && Instant::now() < pending.deadline;
        // The server stamped its counters between send and receipt: with the
        // measured offset, exactly [sent + lower, received + upper]; without
        // one, within the uncertainty in force.
        let (lower_ms, upper_ms) = match &offset {
            Ok((lower, upper)) => (
                measured.sent_ms.checked_add_signed(*lower),
                measured.received_ms.checked_add_signed(*upper),
            ),
            Err(_) => {
                let uncertainty = uncertainty_ms(engine.state());
                (measured.sent_ms.checked_sub(uncertainty), measured.received_ms.checked_add(uncertainty))
            }
        };
        if !pending.retired && sampled < pending.deadline
            && let (Some(lower_ms), Some(upper_ms)) = (lower_ms, upper_ms)
            && lower_ms <= upper_ms
        {
            crate::execution::record_usage(
                engine,
                response,
                mm_core::request_budget::TimeRange { lower_ms, upper_ms },
                Some(format!("service/{id}")),
            )?;
        } else {
            crate::execution::record_restrictions(engine, response)?;
        }
        if engine.state().services.contains_key(&id) {
            engine.apply(Event::ServiceResult {
                id,
                evidence_hash: (usable && !pending.retired).then(|| crate::hash(&response.body)),
            })?;
        }
        if pending.retired {
            return Ok(Some(Outcome::Failed("discarded invalidated clock authority after accounting".into())));
        }
        if !usable {
            return self
                .fail(
                    engine,
                    format!("clock response unusable: status={} complete={} old_epoch={} causal={} proof_remaining_ns={:?} worker_overdue_ns={} receipt_to_commit_ns={}",
                        response.status, response.complete, measured.request_started_ns<self.minimum_request_ns,
                        measured.receive_ns>=measured.request_started_ns && measured.receive_ns<=now_ns
                            && measured.received_ms.checked_mul(1_000_000).is_some_and(|ns|ns<=measured.anchor_wall_ns),
                        valid_until.map(|end|end.saturating_sub(now_ns)),
                        sampled.saturating_duration_since(pending.deadline).as_nanos(),
                        now_ns.saturating_sub(measured.receive_ns)),
                )
                .map(Some);
        }
        let offset = match offset {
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
            self.schedule_retry(Instant::now())?;
            return Ok(Some(Outcome::Failed(
                "clock response superseded by a newer receipt".into(),
            )));
        }
        // A round trip straddling a `recvWindow` edge cannot show the offset
        // inside, nor outside: the measurement failed, it is not evidence of
        // a clock out of bounds. Only an interval wholly outside is.
        let Some((uncertainty, _)) = calibration else {
            if crate::rest::binance_clock_outside(offset)? {
                return self.trip(engine, format!(
                    "server clock offset {}..{} ms puts signed requests outside recvWindow",
                    offset.0, offset.1)).map(Some);
            }
            return self.fail(engine, format!(
                "server clock offset {}..{} ms inconclusive: round trip straddles a recvWindow edge",
                offset.0, offset.1)).map(Some);
        };
        let observation = clock_observation(
            &engine.state().config.contract, &response.body, measured.receive_ns,
            measured.request_started_ns, measured.anchor_wall_ns,
            measured.received_ms.checked_add_signed(offset.0).ok_or("server timestamp overflow")?,
            valid_until, offset,
            Some(uncertainty), self.admission, self.timeout,
        )?;
        // Durable accounting may have consumed the balance of the old lease.
        if let Some(trip) = self.expire_if_due(engine, Instant::now())? {
            return Ok(Some(trip));
        }
        engine.apply(Event::AuthorityObservation(observation))?;
        self.schedule_before_expiry(sampled, now_ns, valid_until.ok_or("clock validity overflow")?)?;
        Ok(Some(Outcome::Within(offset)))
    }
    fn fail(&mut self, engine: &mut Engine, reason: String) -> Result<Outcome> {
        engine.apply(Event::AuthorityUnavailable {
            endpoint: "/fapi/v1/time".into(),
            reason: reason.clone(),
            now_ns: engine.state().clock_ns,
        })?;
        // Retry within the old proof when possible. start() still checks
        // admission, cooldown, worker ownership and the unmodified expiry.
        self.schedule_retry(Instant::now())?;
        Ok(Outcome::Failed(reason))
    }

    fn schedule_retry(&mut self, now: Instant) -> Result<()> {
        let delay=self.proof_expires.filter(|_| !self.tripped).map_or(self.admission, |expiry|
            expiry.saturating_duration_since(now)
                .saturating_sub(self.admission.saturating_add(self.timeout))
                .min(self.admission));
        self.next_due=now.checked_add(delay).ok_or("clock retry overflow")?;
        Ok(())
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
/// accounting-time policy carries its calibrated uncertainty (`calibrate`),
/// granted only for an interval inside `recvWindow`. `wall_time_ns` is the
/// wall clock anchored at the receipt.
#[allow(clippy::too_many_arguments)]
pub(crate) fn clock_observation(
    contract: &mm_core::contracts::Contract,
    body: &[u8],
    receive_ns: u64,
    request_started_ns: u64,
    anchor_wall_ns: u64,
    server_time_ms: u64,
    valid_until_ns: Option<u64>,
    offset: (i64, i64),
    uncertainty_ms: Option<u64>,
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
        server_time_ms: Some(server_time_ms),
        accounting_time_policy: match uncertainty_ms.filter(|_| crate::rest::check_binance_clock(offset).is_ok()) {
            Some(uncertainty_ms) => Some(mm_core::input::AccountingTimePolicy {
                uncertainty_ms,
                admission_ms: u64::try_from(admission.as_millis())
                    .map_err(|_| "clock admission overflow")?,
                timeout_ms: u64::try_from(timeout.as_millis())
                    .map_err(|_| "clock timeout overflow")?,
            }),
            None => None,
        },
        rate_limits: Default::default(),
        max_open_orders: None,
    })
}

#[test]
fn refresh_reserves_a_failed_read_and_retry_without_renewing_authority() {
    let now = Instant::now();
    let mut check = ClockCheck::new(245, 350, now).unwrap();
    check.schedule_before_expiry(now, 0, 4_000_000_000).unwrap();
    assert_eq!(check.next_due, now + Duration::from_millis(2000));
    assert_eq!(check.proof_expires, Some(now + Duration::from_secs(4)));
    check.schedule_before_expiry(now, 0, 100_000_000).unwrap();
    assert_eq!(check.next_due, now);
    assert_eq!(check.proof_expires, Some(now + Duration::from_millis(100)));
}
