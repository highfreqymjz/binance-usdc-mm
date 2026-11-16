//! Budgeted reads and deadman writes share the order WAL and fencing authority.
use crate::{
    Result,
    auth::Credentials,
    execution::{Binding, DispatchOptions, WireRequest},
    hash,
    rest::{Client, Response},
};
use mm_core::{
    engine::{Engine, Event},
    handoff::MonotonicClock,
    joint::controller::fingerprint,
    service::{Attempt, Kind},
};
use std::collections::BTreeMap;
/// Error returned for a complete but non-2xx or error-body read reply: no
/// evidence either way. Recovery matches on it, so keep it a single constant.
pub const QUERY_REJECTED: &str = "query incomplete/rejected; recovery remains blocked";

pub fn deadman_request(binding: &Binding, countdown_ms: u64) -> Result<WireRequest> {
    binding.validate()?;
    if countdown_ms == 0 {
        return Err("disabling deadman is not an execution capability".into());
    }
    let (path, parameters) = (
        "/fapi/v1/countdownCancelAll",
        BTreeMap::from([
            (
                "symbol".into(),
                binding.contract.identity.instrument.clone(),
            ),
            ("countdownTime".into(), countdown_ms.to_string()),
        ]),
    );
    Ok(WireRequest {
        method: "POST".into(),
        path: path.into(),
        parameters,
    })
}
pub fn validate_deadman_response(
    binding: &Binding,
    countdown_ms: u64,
    response: &Response,
) -> Result<()> {
    if !response.complete || response.status != 200 {
        return Err("incomplete deadman response".into());
    }
    let v: serde_json::Value =
        serde_json::from_slice(&response.body).map_err(|_| "invalid deadman response")?;
    let valid = {
        v["symbol"].as_str() == Some(&binding.contract.identity.instrument)
            && v["countdownTime"]
                .as_u64()
                .or_else(|| v["countdownTime"].as_str().and_then(|s| s.parse().ok()))
                == Some(countdown_ms)
    };
    if !valid {
        return Err("deadman receipt does not match requested countdown/scope".into());
    }
    Ok(())
}
/// A stop's venue sweep: `DELETE /fapi/v1/allOpenOrders` (`algo` false) or
/// `DELETE /fapi/v1/algoOpenOrders` (`algo` true) for the bound symbol.
pub fn sweep_request(binding: &Binding, algo: bool) -> Result<WireRequest> {
    binding.validate()?;
    Ok(WireRequest {
        method: "DELETE".into(),
        path: if algo {
            "/fapi/v1/algoOpenOrders"
        } else {
            "/fapi/v1/allOpenOrders"
        }
        .into(),
        parameters: BTreeMap::from([(
            "symbol".into(),
            binding.contract.identity.instrument.clone(),
        )]),
    })
}
/// Both cancel-alls answer `{"code": 200, "msg": "..."}` when done.
pub fn validate_sweep_response(response: &Response) -> Result<()> {
    if !response.complete || response.status != 200 {
        return Err("incomplete venue cancel-all response".into());
    }
    let v: serde_json::Value =
        serde_json::from_slice(&response.body).map_err(|_| "invalid cancel-all response")?;
    if v["code"].as_i64() != Some(200) {
        return Err("venue cancel-all not confirmed".into());
    }
    Ok(())
}
/// One cancel-all of a stop's venue sweep (final design §13.2), journaled as
/// a service write like the deadman; only a confirmed reply records it.
/// Never a proof that nothing is open: the following reconciliation is.
#[allow(clippy::too_many_arguments)]
pub fn sweep_venue(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    algo: bool,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<Response> {
    binding.bind_engine(engine)?;
    let wire = sweep_request(binding, algo)?;
    let kind = if algo {
        Kind::CancelAllAlgoOrders
    } else {
        Kind::CancelAllOrders
    };
    let response = dispatch_service(
        engine,
        binding,
        id,
        kind,
        &wire,
        client,
        Some(credentials),
        &options,
        clock,
    )?;
    if let Err(reason) = validate_sweep_response(&response) {
        engine.apply(Event::ServiceResult {
            id,
            evidence_hash: None,
        })?;
        return Err(reason);
    }
    engine.apply(Event::VenueCancelled {
        id,
        algo,
        now_ns: clock.now_ns()?,
        evidence_hash: hash(&response.body),
    })?;
    Ok(response)
}
/// No caller-supplied mutation routes: renewal is derived from the bound safety policy.
pub fn renew_deadman(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<Response> {
    binding.bind_engine(engine)?;
    let countdown = engine.state().safety.policy.countdown_ms;
    let wire = deadman_request(binding, countdown)?;
    let response = dispatch_service(
        engine,
        binding,
        id,
        Kind::Deadman,
        &wire,
        client,
        Some(credentials),
        &options,
        clock,
    )?;
    if let Err(reason) = validate_deadman_response(binding, countdown, &response) {
        engine.apply(Event::ServiceResult {
            id,
            evidence_hash: None,
        })?;
        return Err(reason);
    }
    engine.apply(Event::ServiceRenewed {
        id,
        now_ns: clock.now_ns()?,
        countdown_ms: countdown,
        evidence_hash: hash(&response.body),
    })?;
    Ok(response)
}
#[allow(clippy::too_many_arguments)]
pub(crate) fn dispatch_service(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    kind: Kind,
    wire: &WireRequest,
    client: &Client,
    credentials: Option<&Credentials>,
    options: &DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<Response> {
    binding.bind_engine(engine)?;
    if client.venue != binding.venue || client.environment != binding.environment {
        return Err("service transport environment mismatch".into());
    }
    let timeout_ns =
        u64::try_from(client.timeout().as_nanos()).map_err(|_| "service timeout overflow")?;
    if timeout_ns > options.maximum_admission_ns
        || options.timestamp_ms < options.accounting_time.lower_ms
        || options
            .timestamp_ms
            .checked_add(
                u64::try_from(client.timeout().as_millis()).map_err(|_| "timeout overflow")?,
            )
            .is_none_or(|t| t > options.accounting_time.upper_ms)
    {
        return Err("service write outside admitted time bounds".into());
    }
    let now = clock.now_ns()?;
    engine.apply(Event::ServiceAttempt(Attempt {
        id,
        kind,
        request_hash: fingerprint(wire)?,
        now_ns: now,
        accounting_time: options.accounting_time,
    }))?;
    let result = (|| {
        let after = clock.now_ns()?;
        if after < now || after - now > options.maximum_admission_ns {
            return Err("service admission expired before write".into());
        }
        if kind == Kind::Deadman {
            let deadline = after
                .checked_add(timeout_ns)
                .ok_or("deadman deadline overflow")?;
            let h = engine
                .state()
                .health
                .as_ref()
                .ok_or("deadman health unavailable")?;
            if [
                h.valid_until_ns,
                h.public_valid_until_ns,
                h.private_valid_until_ns,
                h.strategy_valid_until_ns,
                h.transport_valid_until_ns,
            ]
            .iter()
            .any(|t| deadline >= *t)
            {
                return Err("deadman health expires before bounded write".into());
            }
        }
        let guard = options.authority.guard(
            options.owner,
            options.term,
            &clock.fencing_sample()?,
            timeout_ns,
        )?;
        let response = client.request(
            &wire.method,
            &wire.path,
            &wire.parameters,
            credentials,
            options.timestamp_ms,
        );
        drop(guard);
        response
    })();
    match result {
        Ok(response) => {
            if response.complete {
                engine.apply(Event::ServiceResponse {
                    id,
                    raw: String::from_utf8(response.body.clone())
                        .map_err(|_| "non-UTF8 service response")?,
                })?;
            }
            crate::execution::record_usage(engine, &response, options.accounting_time)?;
            Ok(response)
        }
        Err(error) => {
            engine.apply(Event::ServiceResult {
                id,
                evidence_hash: None,
            })?;
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn query(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    query: crate::rest::Query,
    client_id: Option<&str>,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<Response> {
    let registry = crate::registry::default_registry();
    let adapter = registry
        .get(binding.venue.name())
        .ok_or("no query adapter for bound venue")?;
    let (wire, private) = adapter.query_request(binding, client, query, client_id)?;
    let response = dispatch_service(
        engine,
        binding,
        id,
        Kind::Query,
        &wire,
        client,
        if private { Some(credentials) } else { None },
        &options,
        clock,
    )?;
    let complete = response.complete
        && (200..300).contains(&response.status)
        && serde_json::from_slice::<serde_json::Value>(&response.body)
            .is_ok_and(|v| v["result"] != "error" && v.get("error").is_none());
    engine.apply(Event::ServiceResult {
        id,
        evidence_hash: if complete {
            Some(hash(&response.body))
        } else {
            None
        },
    })?;
    if !complete {
        return Err(QUERY_REJECTED.into());
    }
    Ok(response)
}

#[allow(clippy::too_many_arguments)]
pub fn history_page(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    pager: &mut crate::binance_history::Pager,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<Vec<serde_json::Value>> {
    if fingerprint(&pager.binding)? != fingerprint(binding)? {
        return Err("history binding mismatch".into());
    }
    let wire = pager.request()?;
    let response = dispatch_service(
        engine,
        binding,
        id,
        Kind::Query,
        &wire,
        client,
        Some(credentials),
        &options,
        clock,
    )?;
    let mut next = pager.clone();
    let result = next.accept(&response);
    engine.apply(Event::ServiceResult {
        id,
        evidence_hash: if result.is_ok() {
            Some(hash(&response.body))
        } else {
            None
        },
    })?;
    let rows = result?;
    *pager = next;
    Ok(rows)
}

/// Up to `capacity` reads can be in flight (one by default: the protection
/// writer; recovery reads use `with_capacity`). Workers own only transport
/// inputs; every
/// budget debit, raw response and completion remains on the engine writer.
pub(crate) struct WriteAuthority {
    pub path: std::path::PathBuf,
    pub owner: String,
    pub term: u64,
    pub maximum_bytes: usize,
    pub clock: crate::driver::Clock,
}
pub(crate) struct PendingRead {
    abandoned: bool,
    kind: Kind,
    id: u64,
    request_hash: String,
    accounting_upper_ms: u64,
    receiver: std::sync::mpsc::Receiver<Result<Response>>,
    permit: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// The worker of a read whose attempt is not yet durable: started by
    /// `launch` after one commit of every staged attempt.
    staged: Option<Box<dyn FnOnce() + Send>>,
}
pub(crate) struct AsyncReads {
    pending: Vec<PendingRead>,
    completed_id: Option<u64>,
    capacity: usize,
}
impl Default for AsyncReads {
    fn default() -> Self {
        Self::with_capacity(1)
    }
}
pub(crate) const READ_PENDING: &str = "recovery read pending";
impl AsyncReads {
    /// Independent reads in flight at once, at most `capacity` (at least 1);
    /// each is admitted, reserved and journaled on its own.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            pending: Vec::new(),
            completed_id: None,
            capacity: capacity.max(1),
        }
    }
    /// Whether `wire` would start a new read (none of it is in flight).
    pub fn needs_admission(&self, wire: &WireRequest) -> Result<bool> {
        let request_hash = fingerprint(wire)?;
        Ok(!self.pending.iter().any(|p| p.request_hash == request_hash))
    }
    pub fn cancel_unsent(&self) {
        for pending in &self.pending {
            let _ = pending.permit.compare_exchange(
                0,
                2,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            );
        }
    }
    pub fn abandon(&mut self, engine: &mut Engine) -> Result<()> {
        self.cancel_unsent();
        for pending in &mut self.pending {
            if !pending.abandoned {
                engine.apply(Event::ServiceResult {
                    id: pending.id,
                    evidence_hash: None,
                })?;
                pending.abandoned = true;
            }
        }
        // A staged read was never started: nothing can still answer it.
        self.pending.retain(|p| p.staged.is_none());
        Ok(())
    }
    /// Starts the staged reads: first one commit makes every staged attempt
    /// (and every record before it) durable, so no read leaves before its
    /// reservation is on disk, and the reads of one wave share that fsync.
    pub fn launch(&mut self, engine: &mut Engine) -> Result<()> {
        if self.pending.iter().all(|p| p.staged.is_none()) {
            return Ok(());
        }
        engine.commit_pending()?;
        for pending in &mut self.pending {
            if let Some(worker) = pending.staged.take() {
                std::thread::Builder::new()
                    .name("recovery-read".into())
                    .spawn(worker)
                    .map_err(|_| "unable to start recovery read worker")?;
            }
        }
        Ok(())
    }
    pub fn completed_id(&self) -> Option<u64> {
        self.completed_id
    }
    pub fn write_pending(&self) -> bool {
        self.pending.iter().any(|p| p.kind == Kind::Deadman)
    }
    #[allow(clippy::too_many_arguments)]
    pub fn poll(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        wire: &WireRequest,
        private: bool,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &mut impl MonotonicClock,
        write: Option<WriteAuthority>,
    ) -> Result<Response> {
        let request_hash = fingerprint(wire)?;
        // An abandoned read keeps its slot until its worker has ended.
        let mut ended = false;
        self.pending.retain(|p| {
            let keep = !p.abandoned
                || matches!(
                    p.receiver.try_recv(),
                    Err(std::sync::mpsc::TryRecvError::Empty)
                );
            ended |= !keep;
            keep
        });
        if ended || self.pending.iter().any(|p| p.abandoned) {
            return Err(READ_PENDING.into());
        }
        let slot = self
            .pending
            .iter()
            .position(|p| p.request_hash == request_hash);
        if slot.is_none() && self.pending.len() >= self.capacity {
            if self.capacity == 1 {
                return Err("recovery read changed while in flight".into());
            }
            return Err(READ_PENDING.into());
        }
        if let Some(slot) = slot {
            let result = match self.pending[slot].receiver.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Err(READ_PENDING.into()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("recovery read worker lost".into())
                }
            };
            let pending = self.pending.remove(slot);
            self.completed_id = Some(pending.id);
            match result {
                Ok(response) => {
                    // A lost authority can never use a stale worker result to
                    // unlock the account. Keep its durable attempt unresolved.
                    let guard = options.authority.guard(
                        options.owner,
                        options.term,
                        &clock.fencing_sample()?,
                        0,
                    )?;
                    drop(guard);
                    if response.complete {
                        engine.apply(Event::ServiceResponse {
                            id: pending.id,
                            raw: String::from_utf8(response.body.clone())
                                .map_err(|_| "non-UTF8 service response")?,
                        })?;
                    }
                    crate::execution::record_usage(
                        engine,
                        &response,
                        mm_core::request_budget::TimeRange {
                            lower_ms: pending.accounting_upper_ms,
                            upper_ms: pending.accounting_upper_ms,
                        },
                    )?;
                    let complete = response.complete
                        && (200..300).contains(&response.status)
                        && serde_json::from_slice::<serde_json::Value>(&response.body)
                            .is_ok_and(|v| v["result"] != "error" && v.get("error").is_none());
                    if pending.kind != Kind::Deadman || !complete {
                        engine.apply(Event::ServiceResult {
                            id: pending.id,
                            evidence_hash: complete.then(|| hash(&response.body)),
                        })?;
                    }
                    if !complete {
                        return Err(QUERY_REJECTED.into());
                    }
                    Ok(response)
                }
                Err(reason) => {
                    engine.apply(Event::ServiceResult {
                        id: pending.id,
                        evidence_hash: None,
                    })?;
                    Err(reason)
                }
            }
        } else {
            binding.bind_engine(engine)?;
            if client.venue != binding.venue || client.environment != binding.environment {
                return Err("service transport environment mismatch".into());
            }
            let timeout_ns =
                u64::try_from(client.timeout().as_nanos()).map_err(|_| "read timeout overflow")?;
            if timeout_ns > options.maximum_admission_ns
                || options.timestamp_ms < options.accounting_time.lower_ms
                || options
                    .timestamp_ms
                    .checked_add(
                        u64::try_from(client.timeout().as_millis())
                            .map_err(|_| "timeout overflow")?,
                    )
                    .is_none_or(|t| t > options.accounting_time.upper_ms)
            {
                return Err("service read outside admitted bounds".into());
            }
            let now = clock.now_ns()?;
            let guard = options.authority.guard(
                options.owner,
                options.term,
                &clock.fencing_sample()?,
                timeout_ns,
            )?;
            let id = engine
                .state()
                .last_service_id
                .checked_add(1)
                .ok_or("service id overflow")?;
            let kind = if write.is_some() {
                Kind::Deadman
            } else {
                Kind::Query
            };
            engine.apply(Event::ServiceAttempt(Attempt {
                id,
                kind,
                request_hash: request_hash.clone(),
                now_ns: now,
                accounting_time: options.accounting_time,
            }))?;
            let client = client.clone();
            let credentials = if private {
                Some(Credentials::new(
                    credentials.key.clone(),
                    credentials.secret.clone(),
                )?)
            } else {
                None
            };
            let wire = wire.clone();
            let timestamp = options.timestamp_ms;
            let deadline = std::time::Instant::now()
                .checked_add(std::time::Duration::from_nanos(
                    options.maximum_admission_ns,
                ))
                .ok_or("read deadline overflow")?;
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let permit = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
            let worker_permit = permit.clone();
            // Reads cannot mutate venue state. Do not hold the authority file
            // lock across slow network I/O and thereby prevent lease renewal.
            drop(guard);
            let worker = move || {
                let result = (|| {
                    if std::time::Instant::now() >= deadline {
                        Err("read admission expired".into())
                    } else {
                        let _guard = if let Some(mut proof) = write {
                            let authority = mm_core::fencing::Authority::open(
                                &proof.path,
                                proof.maximum_bytes,
                            )?;
                            Some(authority.guard(
                                &proof.owner,
                                proof.term,
                                &proof.clock.fencing_sample()?,
                                timeout_ns,
                            )?)
                        } else {
                            None
                        };
                        if worker_permit
                            .compare_exchange(
                                0,
                                1,
                                std::sync::atomic::Ordering::SeqCst,
                                std::sync::atomic::Ordering::SeqCst,
                            )
                            .is_err()
                        {
                            return Err("service permit revoked before write".into());
                        }
                        client.request(
                            &wire.method,
                            &wire.path,
                            &wire.parameters,
                            credentials.as_ref(),
                            timestamp,
                        )
                    }
                })();
                let _ = sender.send(result);
            };
            // An attempt still pending in the journal (a deferred query
            // attempt) is staged until `launch` has made it durable; a
            // durable one (every deadman attempt) starts at once.
            let staged = if engine.pending_records() > 0 {
                Some(Box::new(worker) as Box<dyn FnOnce() + Send>)
            } else {
                std::thread::Builder::new()
                    .name("recovery-read".into())
                    .spawn(worker)
                    .map_err(|_| "unable to start recovery read worker")?;
                None
            };
            self.pending.push(PendingRead {
                abandoned: false,
                kind,
                id,
                request_hash,
                accounting_upper_ms: options.accounting_time.upper_ms,
                receiver,
                permit,
                staged,
            });
            Err(READ_PENDING.into())
        }
    }
}

#[cfg(test)]
mod async_tests {
    use super::*;
    #[test]
    fn pending_read_poll_is_nonblocking_and_does_not_admit_again() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
        let config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
        let authority =
            mm_core::fencing::Authority::create(&dir.path().join("lease"), "test".into(), 4096)
                .unwrap();
        let mut clock = crate::driver::Clock {
            origin: std::time::Instant::now(),
            base_ns: 1,
            epoch: "test".into(),
        };
        let client = Client::new(
            binding.venue,
            binding.environment,
            std::time::Duration::from_secs(1),
            4096,
        )
        .unwrap();
        let credentials = Credentials::new("synthetic".into(), vec![1]).unwrap();
        let wire = client
            .query_wire(
                crate::rest::Query::Account,
                &binding.contract.identity.instrument,
                None,
            )
            .unwrap()
            .0;
        let (_sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut reads = AsyncReads {
            completed_id: None,
            pending: vec![PendingRead {
                abandoned: false,
                kind: Kind::Query,
                id: 1,
                request_hash: fingerprint(&wire).unwrap(),
                accounting_upper_ms: 1000,
                receiver,
                permit: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
                staged: None,
            }],
            capacity: 1,
        };
        let sequence = engine.state().sequence;
        let started = std::time::Instant::now();
        for _ in 0..100 {
            let options = DispatchOptions {
                accounting_time: mm_core::request_budget::TimeRange {
                    lower_ms: 0,
                    upper_ms: 1000,
                },
                maximum_admission_ns: 1_000_000_000,
                maximum_response_bytes: 4096,
                authority: &authority,
                owner: "test",
                term: 1,
                timestamp_ms: 0,
            };
            assert_eq!(
                reads
                    .poll(
                        &mut engine,
                        &binding,
                        &wire,
                        true,
                        &client,
                        &credentials,
                        options,
                        &mut clock,
                        None,
                    )
                    .unwrap_err(),
                READ_PENDING
            );
        }
        assert_eq!(engine.state().sequence, sequence);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        // A disconnected epoch keeps its single occupied slot until the old
        // worker finishes; its result can never become evidence for a new run.
        reads.pending[0].abandoned = true;
        _sender.send(Err("old epoch response".into())).unwrap();
        let options = DispatchOptions {
            accounting_time: mm_core::request_budget::TimeRange {
                lower_ms: 0,
                upper_ms: 1000,
            },
            maximum_admission_ns: 1_000_000_000,
            maximum_response_bytes: 4096,
            authority: &authority,
            owner: "test",
            term: 1,
            timestamp_ms: 0,
        };
        assert_eq!(
            reads
                .poll(
                    &mut engine,
                    &binding,
                    &wire,
                    true,
                    &client,
                    &credentials,
                    options,
                    &mut clock,
                    None
                )
                .unwrap_err(),
            READ_PENDING
        );
        assert!(reads.pending.is_empty());
        assert_eq!(engine.state().sequence, sequence);
    }
    /// A staged read starts only from `launch`, and only after the commit
    /// that makes every pending record (its own deferred attempt included)
    /// durable: the worker finds them on disk.
    #[test]
    fn a_staged_read_starts_only_after_its_attempt_is_on_disk() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
        let config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal");
        let mut engine = Engine::create(&path, config, 1 << 20).unwrap();
        engine
            .set_group_commit(Some(mm_core::journal::GroupCommit {
                maximum_records: usize::MAX,
                maximum_bytes: usize::MAX,
                maximum_age: std::time::Duration::from_secs(3600),
            }))
            .unwrap();
        let event = Event::RequestObserved {
            time: mm_core::request_budget::TimeRange {
                lower_ms: 0,
                upper_ms: 1,
            },
            used: Default::default(),
        };
        assert!(engine.deferrable(&event));
        engine.apply(event).unwrap();
        assert_eq!(engine.pending_records(), 1);
        let durable_before = mm_core::journal::Journal::read(&path, 1 << 20)
            .unwrap()
            .len();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let watched = path.clone();
        let mut reads = AsyncReads::with_capacity(2);
        reads.pending.push(PendingRead {
            abandoned: false,
            kind: Kind::Query,
            id: 1,
            request_hash: "a".repeat(64),
            accounting_upper_ms: 1,
            receiver,
            permit: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            staged: Some(Box::new(move || {
                let rows = mm_core::journal::Journal::read(&watched, 1 << 20)
                    .unwrap()
                    .len();
                let _ = sender.send(Ok(Response {
                    complete: rows == durable_before + 1,
                    status: 200,
                    body: vec![],
                    retry_after_seconds: None,
                    counters: Default::default(),
                }));
            })),
        });
        // Not started: nothing can answer before `launch`.
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(reads.pending[0].receiver.try_recv().is_err());
        reads.launch(&mut engine).unwrap();
        assert_eq!(engine.pending_records(), 0);
        assert!(reads.pending[0].staged.is_none());
        let answer = reads.pending[0]
            .receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap()
            .unwrap();
        assert!(answer.complete, "the worker ran before the commit");
    }
}
