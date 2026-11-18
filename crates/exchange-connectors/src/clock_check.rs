//! Periodic re-measurement of the venue's server clock while execution runs
//! (Binance `GET /fapi/v1/time`).
//!
//! The driver first measures through durable request admission before it
//! opens the stream/signed-request gate. A host clock can drift or step later.
//! Every `execution.clock_check_interval_ms` the driver measures again: the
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
pub const SERVER_CLOCK_HALT: &str = "server_clock_offset";
/// Default `execution.clock_check_interval_ms`.
pub const DEFAULT_CLOCK_CHECK_INTERVAL_MS: u64 = 300_000;
/// Measurements failing in a row (transport, HTTP or admission) after which
/// the offset counts as unverified.
pub const MAXIMUM_CLOCK_CHECK_FAILURES: u32 = 3;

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
    pub fn new(
        interval_ms: u64,
        uncertainty_ms: u64,
        timeout_ms: u64,
        admission_ms: u64,
        now: Instant,
    ) -> Result<Self> {
        if interval_ms == 0 || timeout_ms == 0 || admission_ms < timeout_ms {
            return Err(
                "clock interval/timeout must be positive and admission must cover timeout".into(),
            );
        }
        let interval = Duration::from_millis(interval_ms);
        let validity_ns = interval_ms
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
    pub fn tripped(&self) -> bool {
        self.tripped
    }
    pub fn request_now(&mut self, now: Instant) {
        self.next_due = now;
    }
    /// Starts a measurement when one is due: none in flight, the interval
    /// passed, and no recorded rate-limit cooldown may still hold at
    /// `wall_ms` (venue time within `uncertainty_ms` of it). `admit` books
    /// the request in the request budget and returns its service id;
    /// `send` runs on its own thread.
    pub fn start(
        &mut self,
        engine: &mut Engine,
        now: Instant,
        wall_ms: u64,
        admit: impl FnOnce(&mut Engine) -> Result<u64>,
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
        let id = match admit(engine) {
            Ok(id) => id,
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
            .ok_or("clock permit overflow")?;
        let deadline = permit_deadline
            .checked_add(self.timeout)
            .ok_or("clock completion overflow")?;
        let (tx, rx) = mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("clock-check".into())
            .spawn(move || {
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
    pub fn invalidate(&mut self, engine: &mut Engine, now_ns: u64) -> Result<()> {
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
    pub fn poll(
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
        engine.apply(Event::ServiceResponse { id, raw })?;
        engine.commit_pending()?;
        if pending.retired {
            return Ok(Some(Outcome::Failed(
                "discarded clock response from an invalidated request".into(),
            )));
        }
        // Sample after dequeuing and durability: sampling before try_recv can
        // race a new arrival and falsely label its genuine receipt as future.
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
        let state = engine.state();
        let wall_time_ns = measured.anchor_wall_ns;
        engine.apply(Event::AuthorityObservation(
            mm_core::input::AuthorityObservation {
                endpoint: "/fapi/v1/time".into(),
                evidence_hash: crate::hash(&response.body),
                contract_sha256: mm_core::joint::controller::fingerprint(&state.config.contract)?,
                receive_ns: measured.receive_ns,
                wall_time_ns: Some(wall_time_ns),
                valid_until_ns: valid_until,
                clock_offset_ms: Some(offset),
                accounting_time_policy: crate::rest::check_binance_clock(
                    offset,
                    self.uncertainty_ms,
                )
                .is_ok()
                .then_some(mm_core::input::AccountingTimePolicy {
                    uncertainty_ms: self.uncertainty_ms,
                    admission_ms: u64::try_from(self.admission.as_millis())
                        .map_err(|_| "clock admission overflow")?,
                    timeout_ms: u64::try_from(self.timeout.as_millis())
                        .map_err(|_| "clock timeout overflow")?,
                }),
                rate_limits: Default::default(),
            },
        ))?;
        self.failures = 0;
        match crate::rest::check_binance_clock(offset, self.uncertainty_ms) {
            Ok(()) => Ok(Some(Outcome::Within(offset))),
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

#[cfg(test)]
mod tests {
    //! Driven with an injected clock (`now`, `wall_ms`), an injected
    //! admission and an injected transport. The server-time bodies follow
    //! the documented `{"serverTime": ...}` (fixtures/binance/serverTime.json).
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };

    const UNCERTAINTY: u64 = 500;
    const INTERVAL: u64 = 300_000;
    const WALL: u64 = 1_700_000_000_000;

    fn engine(dir: &std::path::Path) -> (Engine, crate::bootstrap::Proof) {
        let mut config: crate::daemon::ConfigFile = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let mut costs = config.core.requests.command_costs["query"].clone();
        costs.insert("x-mbx-used-weight-1m".into(), 1);
        let limit = config.core.requests.budget.limits["account"].clone();
        config
            .core
            .requests
            .budget
            .limits
            .insert("x-mbx-used-weight-1m".into(), limit);
        config
            .core
            .requests
            .command_costs
            .insert("public_read".into(), costs);
        let mut engine = Engine::create(&dir.join("core.wal"), config.core, 1 << 20).unwrap();
        engine
            .apply(Event::BindAdapter {
                fingerprint: "c".repeat(64),
            })
            .unwrap();
        // Use the production conservative bootstrap: charge every current
        // window to capacity, then admit only after its quiet/drain boundary.
        let proof = crate::bootstrap::prepare(
            &engine,
            &crate::bootstrap::Policy {
                exclusive_scopes: engine
                    .state()
                    .requests
                    .budget
                    .limits
                    .keys()
                    .cloned()
                    .collect(),
                transport_drain_ms: 1,
            },
            mm_core::request_budget::TimeRange {
                lower_ms: WALL,
                upper_ms: WALL,
            },
        )
        .unwrap();
        crate::bootstrap::commit(&mut engine, &proof).unwrap();
        (engine, proof)
    }
    fn server_time(server_ms: u64, status: u16) -> Measured {
        Measured {
            response: Response {
                complete: true,
                status,
                body: format!(r#"{{"serverTime": {server_ms}}}"#).into_bytes(),
                retry_after_seconds: None,
                counters: Default::default(),
            },
            sent_ms: WALL,
            received_ms: WALL + 20,
            request_started_ns: 1,
            receive_ns: 20_000_001,
            anchor_wall_ns: (WALL + 20) * 1_000_000,
        }
    }
    struct Bench {
        _dir: tempfile::TempDir,
        engine: Engine,
        check: ClockCheck,
        origin: Instant,
        admitted: Arc<AtomicU32>,
        bootstrap: crate::bootstrap::Proof,
    }
    impl Bench {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let origin = Instant::now();
            let (engine, bootstrap) = engine(dir.path());
            Self {
                engine,
                _dir: dir,
                check: ClockCheck::new(INTERVAL, UNCERTAINTY, 1_000, 1_000, origin).unwrap(),
                origin,
                admitted: Arc::new(AtomicU32::new(0)),
                bootstrap,
            }
        }
        fn at(&self, ms: u64) -> Instant {
            self.origin + Duration::from_millis(ms)
        }
        /// Starts a measurement `at_ms` after the startup one and returns
        /// what it ends with (None: none was due).
        fn measure(&mut self, at_ms: u64, reply: Result<Measured>) -> Option<Outcome> {
            self.measure_at(at_ms, reply, at_ms * 1_000_000 + 25_000_000, false)
        }
        fn measure_at(
            &mut self,
            at_ms: u64,
            reply: Result<Measured>,
            observed_ns: u64,
            invalidate: bool,
        ) -> Option<Outcome> {
            let request_ns = at_ms * 1_000_000;
            let reply = reply.map(|mut measured| {
                measured.request_started_ns = request_ns;
                measured.receive_ns = request_ns + 20_000_000;
                measured.sent_ms += at_ms;
                measured.received_ms += at_ms;
                measured.anchor_wall_ns += at_ms * 1_000_000;
                let mut body: serde_json::Value =
                    serde_json::from_slice(&measured.response.body).unwrap();
                body["serverTime"] = (body["serverTime"].as_u64().unwrap() + at_ms).into();
                measured.response.body = serde_json::to_vec(&body).unwrap();
                measured
            });
            let admitted = self.admitted.clone();
            let bootstrap = self.bootstrap.clone();
            let now = self.at(at_ms);
            let started = self
                .check
                .start(
                    &mut self.engine,
                    now,
                    WALL + at_ms,
                    move |engine| {
                        let id = u64::from(admitted.fetch_add(1, Ordering::SeqCst) + 1);
                        let time = mm_core::request_budget::TimeRange {
                            lower_ms: WALL + at_ms,
                            upper_ms: WALL + at_ms + 1_000,
                        };
                        if !crate::bootstrap::ready(&bootstrap, time) {
                            return Err(
                                "clock fixture has not drained its bootstrap windows".into()
                            );
                        }
                        engine.apply(Event::RequestExclusiveWindows {
                            time,
                            exclusive_since_ms: bootstrap.exclusive_since_ms,
                            proof_hash: mm_core::joint::controller::fingerprint(&bootstrap)?,
                        })?;
                        engine.apply(Event::ServiceAttempt(mm_core::service::Attempt {
                            id,
                            kind: mm_core::service::Kind::PublicRead,
                            request_hash: "a".repeat(64),
                            now_ns: request_ns,
                            accounting_time: time,
                        }))?;
                        Ok(id)
                    },
                    move || reply,
                )
                .unwrap();
            if started.is_some() {
                return started;
            }
            self.check.inflight.as_ref()?;
            if invalidate {
                self.check
                    .invalidate(&mut self.engine, request_ns + 10_000_000)
                    .unwrap();
                // Maintenance can retire the service reservation before a
                // delayed worker returns; its raw response still belongs in WAL.
                self.engine
                    .apply(Event::RetireRequests {
                        time: mm_core::request_budget::TimeRange {
                            lower_ms: WALL + at_ms + 120_000,
                            upper_ms: WALL + at_ms + 121_000,
                        },
                    })
                    .unwrap();
                assert!(self.engine.state().services.is_empty());
            }
            loop {
                if let Some(outcome) = self
                    .check
                    .poll(&mut self.engine, || Ok(observed_ns))
                    .unwrap()
                {
                    return Some(outcome);
                }
                std::thread::yield_now();
            }
        }
        fn halted(&self) -> bool {
            self.engine.state().halted.contains(SERVER_CLOCK_HALT)
        }
    }

    #[test]
    fn a_measurement_is_due_every_interval_and_booked_in_the_request_budget() {
        let mut b = Bench::new();
        assert_eq!(b.measure(INTERVAL - 1, Ok(server_time(WALL, 200))), None);
        assert_eq!(b.admitted.load(Ordering::SeqCst), 0);
        let outcome = b.measure(INTERVAL, Ok(server_time(WALL + 10, 200)));
        assert_eq!(outcome, Some(Outcome::Within((-10, 10))));
        assert_eq!(b.admitted.load(Ordering::SeqCst), 1);
        // The admitted request is completed with its actual response evidence.
        assert_eq!(b.engine.state().services.len(), 1);
        assert!(b.engine.state().services[&1].evidence_hash.is_some());
        // Not again before another interval.
        assert_eq!(b.measure(INTERVAL + 1, Ok(server_time(WALL, 200))), None);
        assert!(
            b.measure(2 * INTERVAL, Ok(server_time(WALL, 200)))
                .is_some()
        );
        assert!(!b.halted());
    }

    #[test]
    fn raw_clock_response_precedes_counters_completion_and_actual_receipt_authority() {
        let mut b = Bench::new();
        b.engine
            .set_group_commit(Some(mm_core::journal::GroupCommit {
                maximum_records: usize::MAX,
                maximum_bytes: usize::MAX,
                maximum_age: Duration::from_secs(3_600),
            }))
            .unwrap();
        let mut measured = server_time(WALL + 10, 200);
        measured
            .response
            .counters
            .insert("x-mbx-used-weight-1m".into(), 7);
        assert!(matches!(
            b.measure(INTERVAL, Ok(measured)),
            Some(Outcome::Within(_))
        ));
        let records =
            mm_core::journal::Journal::read(&b._dir.path().join("core.wal"), 1 << 20).unwrap();
        let position = |name: &str| {
            records
                .iter()
                .position(|record| record.payload.get(name).is_some())
                .unwrap()
        };
        let raw = position("ServiceResponse");
        assert!(position("ServiceAttempt") < raw);
        assert!(raw < position("RequestObserved"));
        assert!(position("RequestObserved") < position("ServiceResult"));
        assert!(position("ServiceResult") < position("AuthorityObservation"));
        let envelope: serde_json::Value = serde_json::from_str(
            records[raw].payload["ServiceResponse"]["raw"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        let response: Response = serde_json::from_value(envelope["response"].clone()).unwrap();
        let proof = &b.engine.state().authority_sources["/fapi/v1/time"];
        assert_eq!(envelope["request_started_ns"], INTERVAL * 1_000_000);
        assert_eq!(proof.receive_ns, INTERVAL * 1_000_000 + 20_000_000);
        assert_eq!(proof.wall_time_ns, Some((WALL + INTERVAL + 20) * 1_000_000));
        assert_eq!(proof.evidence_hash, crate::hash(&response.body));
        assert_eq!(
            proof.valid_until_ns,
            Some(INTERVAL * 1_000_000 + b.check.validity_ns)
        );
        assert_eq!(response.counters["x-mbx-used-weight-1m"], 7);
        assert_eq!(b.engine.pending_records(), 0);
    }

    #[test]
    fn deadline_anchor_uses_post_monotonic_wall_without_rewriting_rest_offset() {
        let mut b = Bench::new();
        let mut measured = server_time(WALL + 10, 200);
        // A scheduler pause between the REST wall receipt and the monotonic
        // receipt must not make the terminal server-time upper bound earlier.
        measured.anchor_wall_ns += 7_000_000;
        assert!(matches!(
            b.measure(INTERVAL, Ok(measured)),
            Some(Outcome::Within(_))
        ));
        let proof = &b.engine.state().authority_sources["/fapi/v1/time"];
        assert_eq!(proof.wall_time_ns, Some((WALL + INTERVAL + 27) * 1_000_000));
        assert_eq!(proof.clock_offset_ms, Some((-10, 10)));
        let mut reversed = server_time(WALL + 10, 200);
        reversed.anchor_wall_ns -= 1;
        let mut b = Bench::new();
        assert!(matches!(
            b.measure(INTERVAL, Ok(reversed)),
            Some(Outcome::Failed(_))
        ));
        assert!(
            !b.engine
                .state()
                .authority_sources
                .contains_key("/fapi/v1/time")
        );
    }

    #[test]
    fn stale_and_invalidated_clock_responses_cannot_refresh_authority() {
        let mut b = Bench::new();
        let expired_ns = INTERVAL * 1_000_000 + b.check.validity_ns;
        assert!(matches!(
            b.measure_at(INTERVAL, Ok(server_time(WALL + 10, 200)), expired_ns, false),
            Some(Outcome::Failed(_))
        ));
        assert!(b.engine.state().services[&1].unknown);
        assert!(
            !b.engine
                .state()
                .authority_sources
                .contains_key("/fapi/v1/time")
        );
        let mut b = Bench::new();
        assert!(matches!(
            b.measure_at(
                INTERVAL,
                Ok(server_time(WALL + 10, 200)),
                INTERVAL * 1_000_000 + 25_000_000,
                true
            ),
            Some(Outcome::Failed(_))
        ));
        assert!(
            !b.engine
                .state()
                .authority_sources
                .contains_key("/fapi/v1/time")
        );
        let records =
            mm_core::journal::Journal::read(&b._dir.path().join("core.wal"), 1 << 20).unwrap();
        assert!(
            records
                .iter()
                .any(|record| record.payload.get("ServiceResponse").is_some())
        );
        assert!(
            !records
                .iter()
                .any(|record| record.payload.get("AuthorityObservation").is_some())
        );
    }

    #[test]
    fn no_measurement_while_a_rate_limit_cooldown_may_hold() {
        let mut b = Bench::new();
        b.engine
            .apply(Event::RequestThrottled {
                upper_server_ms: WALL + INTERVAL,
                retry_after_ms: Some(60_000),
                ban: false,
            })
            .unwrap();
        let until = WALL + INTERVAL + 60_000;
        // Cooldown, then the clock allowance past it: nothing is sent.
        for at in [INTERVAL, until - WALL + UNCERTAINTY] {
            assert_eq!(b.measure(at, Ok(server_time(WALL, 200))), None);
        }
        assert_eq!(b.admitted.load(Ordering::SeqCst), 0);
        assert!(
            b.measure(until - WALL + UNCERTAINTY + 1, Ok(server_time(WALL, 200)))
                .is_some()
        );
        assert_eq!(b.admitted.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn an_offset_beyond_the_assumed_bound_latches_the_halt_for_the_run() {
        let mut b = Bench::new();
        // The server is 900 ms ahead: beyond server_uncertainty_ms (500).
        let outcome = b.measure(INTERVAL, Ok(server_time(WALL + 900, 200)));
        assert!(matches!(outcome, Some(Outcome::Tripped(ref r)) if r.contains("exceeds")));
        assert!(b.halted());
        assert!(b.check.tripped());
        // A later good measurement does not clear it.
        assert_eq!(
            b.measure(2 * INTERVAL, Ok(server_time(WALL + 10, 200))),
            Some(Outcome::Within((-10, 10)))
        );
        assert!(b.halted());
    }

    #[test]
    fn a_signed_request_outside_recv_window_latches_the_halt() {
        let mut b = Bench::new();
        b.check.uncertainty_ms = 6_000;
        // 4.98 to 5 s behind the server: within the bound, outside recvWindow.
        let outcome = b.measure(INTERVAL, Ok(server_time(WALL + 5_000, 200)));
        assert!(matches!(outcome, Some(Outcome::Tripped(_))), "{outcome:?}");
        assert!(b.halted());
    }

    #[test]
    fn repeated_failed_measurements_leave_the_offset_unverified() {
        let mut b = Bench::new();
        let mut at = INTERVAL;
        for _ in 0..2 {
            let outcome = b.measure(at, Ok(server_time(WALL, 503)));
            assert!(matches!(outcome, Some(Outcome::Failed(_))), "{outcome:?}");
            at += INTERVAL;
        }
        // A good one in between resets the count.
        assert!(matches!(
            b.measure(at, Ok(server_time(WALL, 200))),
            Some(Outcome::Within(_))
        ));
        at += INTERVAL;
        assert!(matches!(
            b.measure(at, Err("connection reset".into())),
            Some(Outcome::Failed(_))
        ));
        at += INTERVAL;
        assert!(matches!(
            b.measure(at, Ok(server_time(WALL, 503))),
            Some(Outcome::Failed(_))
        ));
        assert!(!b.halted());
        at += INTERVAL;
        let outcome = b.measure(at, Ok(server_time(WALL, 200)));
        assert!(matches!(outcome, Some(Outcome::Within(_))));
        for _ in 0..3 {
            at += INTERVAL;
            b.measure(at, Err("connection reset".into()));
        }
        assert!(b.halted());
    }

    #[test]
    fn the_interval_must_be_positive() {
        assert!(ClockCheck::new(0, UNCERTAINTY, 1_000, 1_000, Instant::now()).is_err());
    }
}
