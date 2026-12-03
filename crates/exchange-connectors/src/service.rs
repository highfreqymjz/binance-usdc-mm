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
/// A query response that arrived after its completion deadline.
pub const QUERY_LATE: &str = "query response exceeded its bounded completion deadline";

fn persist_response(
    engine: &mut Engine,
    kind: Kind,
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
    // A read's response is group-committed (`Engine::deferrable`): it cannot
    // have changed venue state, and every later send's durable attempt and
    // every reconciliation commits it first. A synchronous fsync here held
    // the event thread 70–150 ms per read on Tokyo, and one of 1.3 s pushed
    // a recovery cycle past its bound. A protective response stays durable
    // at once.
    if kind.reads_only() {
        Ok(())
    } else {
        engine.commit_pending()
    }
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
/// Up to `capacity` reads can be in flight (one by default: the protection
/// writer; recovery reads use `with_capacity`). Workers own only transport
/// inputs; every
/// budget debit, raw response and completion remains on the engine writer.
pub(crate) struct WriteAuthority {
    pub kind: Kind,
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
    /// WAL sequence of the read's `ServiceAttempt`: its worker starts once
    /// that record is durable.
    attempt_sequence: u64,
    request_hash: String,
    accounting_time: mm_core::request_budget::TimeRange,
    maximum_response_bytes: usize,
    completion_deadline: std::time::Instant,
    /// The worker's result and the instant it was produced: lateness is
    /// judged on arrival, not on when the event thread next looked.
    receiver: std::sync::mpsc::Receiver<(Result<Response>, std::time::Instant)>,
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
    /// Starts the staged reads whose attempts are durable: no read leaves
    /// before its reservation is on disk. The fsync runs on the WAL flush
    /// worker, not the event thread (Tokyo: 70–150 ms per recovery step,
    /// once 1.3 s, past the cycle bound); a read whose attempt is still in
    /// flight starts at a later step, and the reads of one wave share that
    /// fsync.
    pub fn launch(&mut self, engine: &mut Engine) -> Result<()> {
        if self.pending.iter().all(|p| p.staged.is_none()) {
            return Ok(());
        }
        engine.flush_pending_async()?;
        for pending in &mut self.pending {
            if pending.staged.is_none() || !engine.command_attempt_durable(pending.attempt_sequence)? {
                continue;
            }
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
        self.pending_write_kind().is_some()
    }
    pub fn pending_write_kind(&self) -> Option<Kind> {
        self.pending.iter().find_map(|pending| {
            (!pending.kind.is_query()).then_some(pending.kind)
        })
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
                Ok((Ok(response), _)) => persist_response(
                    engine,
                    pending.kind,
                    pending.id,
                    &response,
                    pending.maximum_response_bytes,
                )?,
                Ok((Err(_), _)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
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
            let (result, arrived) = match self.pending[slot].receiver.try_recv() {
                Ok(answer) => answer,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    let pending = &mut self.pending[slot];
                    if !pending.kind.is_query()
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
                            "protective service worker exceeded its bounded completion deadline".into()
                        );
                    }
                    return Err(READ_PENDING.into());
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    (Err("recovery read worker lost".into()), std::time::Instant::now())
                }
            };
            let pending = self.pending.remove(slot);
            self.completed_id = Some(pending.id);
            match result {
                Ok(response) => {
                    persist_response(
                        engine,
                        pending.kind,
                        pending.id,
                        &response,
                        pending.maximum_response_bytes,
                    )?;
                    if !engine.state().services.contains_key(&pending.id) {
                        return Err("service response arrived after its reservation retired".into());
                    }
                    if arrived >= pending.completion_deadline {
                        engine.apply(Event::ServiceResult {
                            id: pending.id,
                            evidence_hash: None,
                        })?;
                        // A late read says nothing about the account: the
                        // cycle is retried (`driver::recovery_cycle_failed`).
                        // Tokyo 07:35 UTC: one late account read stopped the
                        // Trader. A late protective request stays fatal.
                        return Err(if pending.kind.is_query() {
                            QUERY_LATE.into()
                        } else {
                            "service response exceeded its bounded completion deadline".into()
                        });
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
                    crate::execution::record_usage(
                        engine,
                        &response,
                        pending.accounting_time,
                        Some(format!("service/{}", pending.id)),
                    )?;
                    let complete = response.complete
                        && (200..300).contains(&response.status)
                        && serde_json::from_slice::<serde_json::Value>(&response.body)
                            .is_ok_and(|v| v["result"] != "error" && v.get("error").is_none());
                    if pending.kind.is_query() || !complete {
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
            let kind = if let Some(proof) = &write {
                proof.kind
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
            let attempt_sequence = engine.wal_sequence();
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
                                || health_deadline.is_some_and(|end| {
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
                                return Err("protective service final write window expired".into());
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
                let _ = sender.send((result, std::time::Instant::now()));
            };
            // An attempt still pending in the journal (a deferred query
            // attempt) is staged until `launch` has made it durable; a
            // durable one (every protective write) starts at once.
            let staged = if !engine.command_attempt_durable(attempt_sequence)? {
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
                attempt_sequence,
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
