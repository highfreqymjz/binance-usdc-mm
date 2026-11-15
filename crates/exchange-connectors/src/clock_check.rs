//! Periodic re-measurement of the venue's server clock while execution runs
//! (Binance `GET /fapi/v1/time`).
//!
//! The driver measures the offset once before it takes authority
//! (`rest::check_binance_clock`); a host clock can drift or be stepped later.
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
//! it takes authority (refusing to start while the offset is out of bounds),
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

/// Completes the request's budget accounting: service id, evidence hash,
/// HTTP status and Retry-After seconds.
pub(crate) type Finish<'a> =
    &'a mut dyn FnMut(&mut Engine, u64, Option<String>, Option<u16>, Option<u64>) -> Result<()>;

pub(crate) struct ClockCheck {
    interval: Duration,
    uncertainty_ms: u64,
    next_due: Instant,
    failures: u32,
    inflight: Option<(u64, mpsc::Receiver<Result<Measured>>)>,
    tripped: bool,
}
impl ClockCheck {
    /// The startup measurement was taken at `now`; the next is due an
    /// interval later.
    pub fn new(interval_ms: u64, uncertainty_ms: u64, now: Instant) -> Result<Self> {
        if interval_ms == 0 {
            return Err("execution.clock_check_interval_ms must be positive".into());
        }
        let interval = Duration::from_millis(interval_ms);
        Ok(Self {
            interval,
            uncertainty_ms,
            next_due: now + interval,
            failures: 0,
            inflight: None,
            tripped: false,
        })
    }
    /// Whether this run latched the halt.
    pub fn tripped(&self) -> bool {
        self.tripped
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
        self.next_due = now + self.interval;
        let id = match admit(engine) {
            Ok(id) => id,
            Err(reason) => {
                return self
                    .fail(engine, format!("clock check not admitted: {reason}"))
                    .map(Some);
            }
        };
        let (tx, rx) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("clock-check".into())
            .spawn(move || {
                let _ = tx.send(send());
            })
            .map_err(|e| e.to_string())?;
        self.inflight = Some((id, rx));
        Ok(None)
    }
    /// Books a finished measurement and judges it.
    pub fn poll(&mut self, engine: &mut Engine, finish: Finish<'_>) -> Result<Option<Outcome>> {
        let Some((id, receiver)) = &self.inflight else {
            return Ok(None);
        };
        let id = *id;
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => Err("clock check worker lost".into()),
        };
        self.inflight = None;
        let measured = match result {
            Ok(measured) => measured,
            Err(reason) => {
                finish(engine, id, None, None, None)?;
                return self
                    .fail(engine, format!("server time query failed: {reason}"))
                    .map(Some);
            }
        };
        let response = &measured.response;
        let usable = response.status == 200 && response.complete;
        finish(
            engine,
            id,
            usable.then(|| crate::hash(&response.body)),
            Some(response.status),
            response.retry_after_seconds,
        )?;
        if !usable {
            return self
                .fail(engine, format!("server time HTTP {}", response.status))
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
        let source = "official/fapi/v1/time";
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |(s, _)| {
                s.checked_add(1).ok_or("clock source sequence overflow")
            })?;
        let state = engine.state();
        let evidence_hash = crate::hash(&response.body);
        let receive_ns = state.clock_ns;
        let wall_time_ns = measured.received_ms.checked_mul(1_000_000);
        let observation = mm_core::input::AuthorityObservation {
            endpoint: "/fapi/v1/time".into(),
            evidence_hash: evidence_hash.clone(),
            contract_sha256: mm_core::joint::controller::fingerprint(&state.config.contract)?,
            receive_ns,
            wall_time_ns,
            valid_until_ns: None,
            clock_offset_ms: Some(offset),
        };
        engine.apply(Event::EvidenceFrame(Box::new(mm_core::input::Frame {
            run_id: state.config.contract.identity.account.clone(),
            identity: state.config.contract.identity.clone(),
            source: source.into(),
            sequence,
            receive_ns,
            wall_time_ns: wall_time_ns.unwrap_or(0),
            exchange_time_ns: None,
            evidence_hash,
            facts: vec![mm_core::input::Fact::AuthorityObservation(observation)],
            continuous: None,
            delivered: None,
        })))?;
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

    fn engine(dir: &std::path::Path) -> Engine {
        let config: crate::daemon::ConfigFile =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        Engine::create(&dir.join("core.wal"), config.core, 1 << 20).unwrap()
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
        }
    }
    struct Bench {
        _dir: tempfile::TempDir,
        engine: Engine,
        check: ClockCheck,
        origin: Instant,
        admitted: Arc<AtomicU32>,
        finished: Vec<(u64, Option<String>, Option<u16>)>,
    }
    impl Bench {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let origin = Instant::now();
            Self {
                engine: engine(dir.path()),
                _dir: dir,
                check: ClockCheck::new(INTERVAL, UNCERTAINTY, origin).unwrap(),
                origin,
                admitted: Arc::new(AtomicU32::new(0)),
                finished: Vec::new(),
            }
        }
        fn at(&self, ms: u64) -> Instant {
            self.origin + Duration::from_millis(ms)
        }
        /// Starts a measurement `at_ms` after the startup one and returns
        /// what it ends with (None: none was due).
        fn measure(&mut self, at_ms: u64, reply: Result<Measured>) -> Option<Outcome> {
            let admitted = self.admitted.clone();
            let now = self.at(at_ms);
            let started = self
                .check
                .start(
                    &mut self.engine,
                    now,
                    WALL + at_ms,
                    move |_| Ok(u64::from(admitted.fetch_add(1, Ordering::SeqCst) + 1)),
                    move || reply,
                )
                .unwrap();
            if started.is_some() {
                return started;
            }
            self.check.inflight.as_ref()?;
            let finished = &mut self.finished;
            let mut finish = |_: &mut Engine, id, hash, status, _| {
                finished.push((id, hash, status));
                Ok(())
            };
            loop {
                if let Some(outcome) = self.check.poll(&mut self.engine, &mut finish).unwrap() {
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
        // The admitted request is completed with its evidence and status.
        assert_eq!(b.finished.len(), 1);
        assert_eq!(b.finished[0].0, 1);
        assert!(b.finished[0].1.is_some());
        assert_eq!(b.finished[0].2, Some(200));
        // Not again before another interval.
        assert_eq!(b.measure(INTERVAL + 1, Ok(server_time(WALL, 200))), None);
        assert!(
            b.measure(2 * INTERVAL, Ok(server_time(WALL, 200)))
                .is_some()
        );
        assert!(!b.halted());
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
        assert!(ClockCheck::new(0, UNCERTAINTY, Instant::now()).is_err());
    }
}
