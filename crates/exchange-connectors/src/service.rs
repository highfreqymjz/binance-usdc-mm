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

fn persist_response(
    engine: &mut Engine,
    id: u64,
    response: &Response,
    maximum: usize,
) -> Result<()> {
    let raw = serde_json::to_string(response).map_err(|e| e.to_string())?;
    if raw.len() > maximum {
        return Err("service response outside bounded evidence contract".into());
    }
    // Status, headers and partial bytes are evidence too. A JSON envelope
    // retains arbitrary body bytes without requiring a complete UTF-8 body.
    engine.apply(Event::ServiceResponse { id, raw })?;
    engine.commit_pending()
}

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
    let timeout_ms = u64::try_from(client.timeout().as_millis()).map_err(|_| "timeout overflow")?;
    if timeout_ns > options.maximum_admission_ns
        || options.timestamp_ms < options.accounting_time.lower_ms
        || options
            .timestamp_ms
            .checked_add(options.maximum_admission_ns.div_ceil(1_000_000))
            .and_then(|time| time.checked_add(timeout_ms))
            .is_none_or(|t| t > options.accounting_time.upper_ms)
    {
        return Err("service write outside admitted time bounds".into());
    }
    let kind = if kind.is_query() {
        Kind::QueryWeighted {
            weight: crate::binance_request_load::request_weight(wire)?,
        }
    } else {
        kind
    };
    let now = clock.now_ns()?;
    engine.apply(Event::ServiceAttempt(Attempt {
        id,
        kind,
        request_hash: fingerprint(wire)?,
        now_ns: now,
        accounting_time: options.accounting_time,
    }))?;
    // Query attempts may be group-committed. The synchronous path has no
    // AsyncReads::launch barrier, so it must persist its own reservation.
    engine.commit_pending()?;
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
        let sample = clock.fencing_sample()?;
        let guard = options
            .authority
            .guard(options.owner, options.term, &sample, timeout_ns)?;
        let final_now = clock.now_ns()?;
        let final_sample = clock.fencing_sample()?;
        if final_now < now
            || final_now.saturating_sub(now) > options.maximum_admission_ns
            || final_sample.epoch != guard.lease.epoch
            || final_sample.lower_ns < sample.lower_ns
            || final_sample
                .upper_ns
                .checked_add(timeout_ns)
                .is_none_or(|t| t >= guard.lease.valid_until_ns)
            || (kind == Kind::Deadman
                && !crate::driver::deadman_write_fits(
                    engine.state().health.as_ref(),
                    final_now,
                    timeout_ns,
                )?)
        {
            return Err("service final write window expired".into());
        }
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
            persist_response(engine, id, &response, options.maximum_response_bytes)?;
            let received = clock.now_ns()?;
            let completion = now
                .checked_add(options.maximum_admission_ns)
                .and_then(|time| time.checked_add(timeout_ns))
                .ok_or("service completion overflow")?;
            if received < now || received >= completion {
                engine.apply(Event::ServiceResult {
                    id,
                    evidence_hash: None,
                })?;
                return Err("service response exceeded its bounded completion deadline".into());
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
        Kind::QueryWeighted {
            weight: crate::binance_request_load::request_weight(&wire)?,
        },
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
        Kind::QueryWeighted {
            weight: crate::binance_request_load::request_weight(&wire)?,
        },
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
    pub watchdog: Option<crate::watchdog::Readiness>,
}
pub(crate) struct PendingRead {
    abandoned: bool,
    kind: Kind,
    id: u64,
    request_hash: String,
    accounting_time: mm_core::request_budget::TimeRange,
    maximum_response_bytes: usize,
    completion_deadline: std::time::Instant,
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
                if engine.state().services.contains_key(&pending.id) {
                    engine.apply(Event::ServiceResult {
                        id: pending.id,
                        evidence_hash: None,
                    })?;
                }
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
        let mut index = 0;
        while index < self.pending.len() {
            let pending = &self.pending[index];
            if !pending.abandoned {
                index += 1;
                continue;
            }
            match pending.receiver.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    index += 1;
                    continue;
                }
                Ok(Ok(response)) => persist_response(
                    engine,
                    pending.id,
                    &response,
                    pending.maximum_response_bytes,
                )?,
                Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
            self.pending.remove(index);
            ended = true;
        }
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
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let pending = &mut self.pending[slot];
                    if pending.kind == Kind::Deadman
                        && std::time::Instant::now() >= pending.completion_deadline
                    {
                        let _ = pending.permit.compare_exchange(
                            0,
                            2,
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                        );
                        if !pending.abandoned {
                            if engine.state().services.contains_key(&pending.id) {
                                engine.apply(Event::ServiceResult {
                                    id: pending.id,
                                    evidence_hash: None,
                                })?;
                            }
                            pending.abandoned = true;
                        }
                        // Do not free this writer slot or report a normal
                        // renewal loss: the worker can still own authority.
                        // The driver fails into its independent takeover path.
                        return Err(
                            "deadman worker exceeded its bounded completion deadline".into()
                        );
                    }
                    return Err(READ_PENDING.into());
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("recovery read worker lost".into())
                }
            };
            let pending = self.pending.remove(slot);
            self.completed_id = Some(pending.id);
            match result {
                Ok(response) => {
                    persist_response(
                        engine,
                        pending.id,
                        &response,
                        pending.maximum_response_bytes,
                    )?;
                    if !engine.state().services.contains_key(&pending.id) {
                        return Err("service response arrived after its reservation retired".into());
                    }
                    if std::time::Instant::now() >= pending.completion_deadline {
                        engine.apply(Event::ServiceResult {
                            id: pending.id,
                            evidence_hash: None,
                        })?;
                        return Err(
                            "service response exceeded its bounded completion deadline".into()
                        );
                    }
                    // A lost authority can never use a stale worker result to
                    // unlock the account. Keep its durable attempt unresolved.
                    let guard = options.authority.guard(
                        options.owner,
                        options.term,
                        &clock.fencing_sample()?,
                        0,
                    )?;
                    drop(guard);
                    crate::execution::record_usage(engine, &response, pending.accounting_time)?;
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
                    if engine.state().services.contains_key(&pending.id) {
                        engine.apply(Event::ServiceResult {
                            id: pending.id,
                            evidence_hash: None,
                        })?;
                    }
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
            let timeout_ms =
                u64::try_from(client.timeout().as_millis()).map_err(|_| "timeout overflow")?;
            if timeout_ns > options.maximum_admission_ns
                || options.timestamp_ms < options.accounting_time.lower_ms
                || options
                    .timestamp_ms
                    .checked_add(options.maximum_admission_ns.div_ceil(1_000_000))
                    .and_then(|time| time.checked_add(timeout_ms))
                    .is_none_or(|t| t > options.accounting_time.upper_ms)
            {
                return Err("service read outside admitted bounds".into());
            }
            let now = clock.now_ns()?;
            let admitted_at = std::time::Instant::now();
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
                Kind::QueryWeighted {
                    weight: crate::binance_request_load::request_weight(wire)?,
                }
            };
            let health_deadline = if kind == Kind::Deadman {
                let health = engine
                    .state()
                    .health
                    .as_ref()
                    .ok_or("deadman health unavailable")?;
                Some(
                    [
                        health.valid_until_ns,
                        health.public_valid_until_ns,
                        health.private_valid_until_ns,
                        health.strategy_valid_until_ns,
                        health.transport_valid_until_ns,
                    ]
                    .into_iter()
                    .min()
                    .ok_or("deadman health deadline absent")?,
                )
            } else {
                None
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
            let deadline = admitted_at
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
                            let sample = proof.clock.fencing_sample()?;
                            let guard =
                                authority.guard(&proof.owner, proof.term, &sample, timeout_ns)?;
                            let protector_deadline = proof
                                .watchdog
                                .as_ref()
                                .map(|watchdog| watchdog.check(&guard.lease, &sample, timeout_ns))
                                .transpose()?
                                .unwrap_or(guard.lease.valid_until_ns);
                            // Filesystem and durable admission latency can
                            // consume the original grant. Refresh both clocks
                            // under the same lock immediately before handoff.
                            let final_now = proof.clock.now_ns()?;
                            let final_sample = proof.clock.fencing_sample()?;
                            if final_now < now
                                || health_deadline.is_none_or(|end| {
                                    final_now.checked_add(timeout_ns).is_none_or(|t| t >= end)
                                })
                                || final_sample.epoch != guard.lease.epoch
                                || final_sample.lower_ns < sample.lower_ns
                                || final_sample
                                    .upper_ns
                                    .checked_add(timeout_ns)
                                    .is_none_or(|t| {
                                        t >= guard.lease.valid_until_ns.min(protector_deadline)
                                    })
                            {
                                return Err("deadman final write window expired".into());
                            }
                            Some(guard)
                        } else {
                            None
                        };
                        if std::time::Instant::now() >= deadline {
                            return Err("service admission expired before socket handoff".into());
                        }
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
                accounting_time: options.accounting_time,
                maximum_response_bytes: options.maximum_response_bytes,
                completion_deadline: deadline
                    .checked_add(std::time::Duration::from_nanos(timeout_ns))
                    .ok_or("service completion deadline overflow")?,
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
    use mm_core::request_budget::TimeRange;
    fn fresh_request_windows(engine: &mut Engine, width_ms: u64) -> TimeRange {
        let proof = crate::bootstrap::prepare(
            engine,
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
            TimeRange {
                lower_ms: 0,
                upper_ms: 0,
            },
        )
        .unwrap();
        crate::bootstrap::commit(engine, &proof).unwrap();
        let time = TimeRange {
            lower_ms: proof.not_before_ms,
            upper_ms: proof.not_before_ms.checked_add(width_ms).unwrap(),
        };
        assert!(crate::bootstrap::ready(&proof, time));
        engine
            .apply(Event::RequestExclusiveWindows {
                time,
                exclusive_since_ms: proof.exclusive_since_ms,
                proof_hash: fingerprint(&proof).unwrap(),
            })
            .unwrap();
        time
    }
    #[test]
    fn retired_partial_service_response_preserves_exact_bytes_without_derived_facts() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
        let config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wal");
        let mut engine = Engine::create(&path, config, 1 << 20).unwrap();
        binding.bind_engine(&mut engine).unwrap();
        let time = fresh_request_windows(&mut engine, 100);
        engine
            .apply(Event::ServiceAttempt(Attempt {
                id: 1,
                kind: Kind::QueryWeighted { weight: 5 },
                request_hash: "b".repeat(64),
                now_ns: 1,
                accounting_time: time,
            }))
            .unwrap();
        engine
            .apply(Event::ServiceResult {
                id: 1,
                evidence_hash: None,
            })
            .unwrap();
        engine
            .apply(Event::RetireRequests {
                time: mm_core::request_budget::TimeRange {
                    lower_ms: time.lower_ms + 120_000,
                    upper_ms: time.upper_ms + 120_000,
                },
            })
            .unwrap();
        assert!(engine.state().services.is_empty());
        let response = Response {
            complete: false,
            status: 429,
            body: vec![0xff, 0, b'{'],
            retry_after_seconds: Some(15),
            counters: BTreeMap::from([("x-mbx-used-weight-1m".into(), 100)]),
        };
        persist_response(&mut engine, 1, &response, 4096).unwrap();
        assert!(engine.state().services.is_empty());
        assert_eq!(engine.state().requests.budget.blocked_until_ms, 0);
        let records = mm_core::journal::Journal::read(&path, 1 << 20).unwrap();
        let raw = records.last().unwrap().payload["ServiceResponse"]["raw"]
            .as_str()
            .unwrap();
        let restored: Response = serde_json::from_str(raw).unwrap();
        assert_eq!(restored.body, response.body);
        assert_eq!(restored.status, response.status);
        assert_eq!(restored.retry_after_seconds, response.retry_after_seconds);
        assert_eq!(restored.counters, response.counters);
        assert!(!restored.complete);
        assert_eq!(engine.pending_records(), 0);
    }
    #[test]
    fn synchronous_query_reservation_is_durable_before_authority_or_socket() {
        struct InspectClock {
            wal: std::path::PathBuf,
            calls: u64,
        }
        impl MonotonicClock for InspectClock {
            fn now_ns(&mut self) -> Result<u64> {
                self.calls += 1;
                if self.calls == 2 {
                    let records = mm_core::journal::Journal::read(&self.wal, 1 << 20)?;
                    assert!(records.iter().any(|record| {
                        record.payload["ServiceAttempt"]["id"].as_u64() == Some(1)
                    }));
                }
                Ok(self.calls)
            }
            fn fencing_sample(&mut self) -> Result<mm_core::fencing::ClockSample> {
                Ok(mm_core::fencing::ClockSample {
                    epoch: "protocol-check".into(),
                    lower_ns: 1,
                    upper_ns: 1,
                })
            }
        }
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let binding: Binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
        let config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let wal = dir.path().join("wal");
        let mut engine = Engine::create(&wal, config, 1 << 20).unwrap();
        binding.bind_engine(&mut engine).unwrap();
        let time = fresh_request_windows(&mut engine, 200);
        engine
            .set_group_commit(Some(mm_core::journal::GroupCommit {
                maximum_records: usize::MAX,
                maximum_bytes: usize::MAX,
                maximum_age: std::time::Duration::from_secs(3600),
            }))
            .unwrap();
        let authority = mm_core::fencing::Authority::create(
            &dir.path().join("authority"),
            "protocol-check".into(),
            4096,
        )
        .unwrap();
        let client = Client::new(
            binding.venue,
            binding.environment,
            std::time::Duration::from_millis(10),
            4096,
        )
        .unwrap();
        let (wire, _) = client
            .query_wire(
                crate::rest::Query::Account,
                &binding.contract.identity.instrument,
                None,
            )
            .unwrap();
        let mut clock = InspectClock { wal, calls: 0 };
        let result = dispatch_service(
            &mut engine,
            &binding,
            1,
            Kind::QueryWeighted { weight: 5 },
            &wire,
            &client,
            None,
            &DispatchOptions {
                accounting_time: time,
                maximum_admission_ns: 100_000_000,
                maximum_response_bytes: 4096,
                authority: &authority,
                owner: "never-acquired",
                term: 1,
                timestamp_ms: time.lower_ms,
            },
            &mut clock,
        );
        // No owner acquired the lock/lease: the transport cannot be reached.
        assert!(result.is_err());
        assert_eq!(clock.calls, 2);
        assert!(engine.state().services.contains_key(&1));
    }

    #[test]
    fn pending_read_poll_is_nonblocking_and_does_not_admit_again() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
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
                kind: Kind::QueryWeighted {
                    weight: crate::binance_request_load::request_weight(&wire).unwrap(),
                },
                id: 1,
                request_hash: fingerprint(&wire).unwrap(),
                accounting_time: mm_core::request_budget::TimeRange {
                    lower_ms: 0,
                    upper_ms: 1000,
                },
                maximum_response_bytes: 4096,
                completion_deadline: std::time::Instant::now() + std::time::Duration::from_secs(10),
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
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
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
            kind: Kind::QueryWeighted { weight: 5 },
            id: 1,
            request_hash: "a".repeat(64),
            accounting_time: mm_core::request_budget::TimeRange {
                lower_ms: 0,
                upper_ms: 1,
            },
            maximum_response_bytes: 4096,
            completion_deadline: std::time::Instant::now() + std::time::Duration::from_secs(10),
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
