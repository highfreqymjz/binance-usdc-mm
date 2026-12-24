//! Budgeted reads and deadman writes share the order WAL and fencing authority.
use crate::{
    Result,
    auth::Credentials,
    execution::{Binding, DispatchOptions, WireRequest},
    rest::{Client, Response},
};
use mm_core::{
    engine::{Engine, Event},
    joint::controller::fingerprint,
    service::{Attempt, Kind},
};
use std::collections::BTreeMap;
/// Error returned for a complete but non-2xx or error-body read reply: no
/// evidence either way. Recovery matches on it, so keep it a single constant.
pub const QUERY_REJECTED: &str = "query incomplete/rejected; recovery remains blocked";
/// A complete answer to a read that the venue refused with -2013, "Order
/// does not exist": the queried client order id names no order there. By
/// itself this is no proof that a request is not still on its way; recovery
/// combines it with the request's own acceptance window.
pub const ORDER_ABSENT: &str = "queried order does not exist at the venue";
/// Binance error code of a query or cancel that names no order.
const BINANCE_NO_SUCH_ORDER: i64 = -2013;
/// A query response that arrived after its completion deadline.
pub const QUERY_LATE: &str = "query response exceeded its bounded completion deadline";
/// An account snapshot read on the command connection (`AsyncReads::poll_ws`)
/// that was not sent or got no answer the outcome rules read: no evidence
/// either way, the cycle is retried like a failed REST transport.
pub const WS_READ_FAILED: &str = "ws-fapi account read failed";

struct ChannelTiming {
    sent_ns: u64,
    receive_ns: u64,
    timeout_ns: u64,
}

/// A worker's reply, with everything that takes a whole pass over it done
/// on the worker: the evidence envelope and its journal payload, the body's
/// parse and hash, and what the reply's consumers take from the parse
/// (`Response::derive`). The event thread commits the record and compares.
pub(crate) struct Answer {
    response: Response,
    channel_timing: Option<ChannelTiming>,
    record: Result<(u64, mm_core::engine::Encoded<str>)>,
}
impl Answer {
    /// Status, headers and partial bytes are evidence too. A JSON envelope
    /// retains arbitrary body bytes without requiring a complete UTF-8 body.
    fn prepare(
        id: u64,
        mut response: Response,
        maximum: usize,
        rules: Option<&Binding>,
    ) -> Self {
        let record = serde_json::to_string(&response)
            .map_err(|e| e.to_string())
            .and_then(|raw| {
                if raw.len() > maximum {
                    return Err("service response outside bounded evidence contract".into());
                }
                Ok((id, mm_core::engine::Encoded::<str>::of(raw.into())?))
            });
        if response.derived.is_none() {
            response.derive(rules);
        }
        Self { response, record, channel_timing: None }
    }
}
fn persist_response(
    engine: &mut Engine,
    kind: Kind,
    record: Result<(u64, mm_core::engine::Encoded<str>)>,
) -> Result<()> {
    let (id, raw) = record?;
    let started = std::time::Instant::now();
    let bytes = raw.json().len();
    engine.service_response(id, &raw)?;
    if started.elapsed().as_millis() >= 100 {
        eprintln!("service response {kind:?}: {bytes} payload bytes journaled in {} ms",
            started.elapsed().as_millis());
    }
    // A read's response is group-committed (`Engine::committed`): every
    // later send's durable attempt and every reconciliation commits it
    // first. Synced here it held the event thread 70–150 ms per read on
    // Tokyo. A protective response stays durable at once.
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
    let v = response.json("invalid deadman response")?;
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
    let v = response.json("invalid cancel-all response")?;
    if v["code"].as_i64() != Some(200) {
        return Err("venue cancel-all not confirmed".into());
    }
    Ok(())
}
/// Up to `capacity` reads can be in flight (one by default: the protection
/// writer; recovery reads use `with_capacity`). Workers own only transport
/// inputs and what is derived from the reply alone (`Answer`); every budget
/// debit, the commit of the raw response and completion remain on the
/// engine writer.
pub(crate) struct WriteAuthority {
    pub kind: Kind,
    pub path: std::path::PathBuf,
    pub owner: String,
    pub term: u64,
    pub maximum_bytes: usize,
    pub clock: crate::driver::Clock,
    pub watchdog: Option<crate::watchdog::Readiness>,
}
type ReadResult = (Result<Answer>, std::time::Instant);

pub(crate) struct PendingRead {
    // A request hash identifies the query, not the lease that admitted it.
    owner: String,
    term: u64,
    abandoned: bool,
    kind: Kind,
    id: u64,
    request_hash: String,
    accounting_time: mm_core::request_budget::TimeRange,
    completion_deadline: std::time::Instant,
    /// The worker's result and the instant it was produced: lateness is
    /// judged on arrival, not on when the event thread next looked.
    receiver: std::sync::mpsc::Receiver<ReadResult>,
    permit: std::sync::Arc<std::sync::atomic::AtomicU8>,
}

impl PendingRead {
    fn new(
        options: &DispatchOptions<'_>, kind: Kind, id: u64, request_hash: String,
        completion_deadline: std::time::Instant,
    ) -> (Self, std::sync::mpsc::SyncSender<ReadResult>) {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let pending = Self {
            owner: options.owner.to_owned(),
            term: options.term,
            abandoned: false,
            kind,
            id,
            request_hash,
            accounting_time: options.accounting_time,
            completion_deadline,
            receiver,
            permit: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
        };
        (pending, sender)
    }
}

type ReadTask = Box<dyn FnOnce() + Send>;

pub(crate) struct TaskPool {
    name: &'static str,
    sender: Option<std::sync::mpsc::Sender<ReadTask>>,
    receiver: Option<std::sync::Arc<std::sync::Mutex<std::sync::mpsc::Receiver<ReadTask>>>>,
    workers: usize,
}

impl TaskPool {
    pub(crate) fn new(name: &'static str) -> Self {
        Self { name, sender: None, receiver: None, workers: 0 }
    }

    pub(crate) fn dispatch(&mut self, task: impl FnOnce() + Send + 'static, concurrency: usize) -> Result<()> {
        if self.sender.is_none() {
            let (sender, receiver) = std::sync::mpsc::channel();
            self.sender = Some(sender);
            self.receiver = Some(std::sync::Arc::new(std::sync::Mutex::new(receiver)));
        }
        while self.workers < concurrency.max(1) {
            let receiver = std::sync::Arc::clone(self.receiver.as_ref().expect("worker receiver initialized"));
            let name = format!("{}-{}", self.name, self.workers);
            std::thread::Builder::new().name(name)
                .spawn(move || {
                    crate::model_lifecycle::placement::leave_event_core();
                    loop {
                        let task = receiver.lock().unwrap_or_else(std::sync::PoisonError::into_inner).recv();
                        match task {
                            Ok(task) => task(),
                            Err(_) => return,
                        }
                    }
                })
                .map_err(|_| format!("unable to start {} worker", self.name))?;
            self.workers += 1;
        }
        self.sender.as_ref().expect("worker sender initialized")
            .send(Box::new(task)).map_err(|_| format!("{} worker stopped", self.name).into())
    }
}

pub(crate) struct AsyncReads {
    pending: Vec<PendingRead>,
    completed_id: Option<u64>,
    capacity: usize,
    ws_worker: TaskPool,
    rest_worker: TaskPool,
    /// Set for the one step of a cycle past its time bound
    /// (`driver::RecoveryTransport::collect_only`).
    collect_only: bool,
}
impl Default for AsyncReads {
    fn default() -> Self {
        Self::with_capacity(1)
    }
}
pub(crate) const RENEWAL_PROOF_EXPIRED: &str = "deadman health expired before admission";
pub(crate) const READ_ADMISSION_EXPIRED:&str="recovery read expired before dispatch";
pub(crate) const READ_PENDING: &str = "recovery read pending";

pub(crate) fn renewal_contention(reason: &str) -> bool {
    matches!(reason, "authority currently held: lock busy" | "authority currently held: record replaced")
}

// The sample passed to guard predates the file read. A suspended worker
// can resume after expiry, even when no successor has claimed the lease.
pub(crate) fn check_response_authority(
    authority: &mm_core::fencing::Authority, owner: &str, term: u64, clock: &crate::driver::Clock,
) -> Result<()> {
    let sample = clock.fencing_sample()?;
    let guard = authority.guard(owner, term, &sample, 0)?;
    let now = clock.fencing_sample()?;
    if now.epoch != guard.lease.epoch || now.lower_ns < sample.upper_ns
        || now.upper_ns >= guard.lease.valid_until_ns
    {
        return Err("authority expired while validating service response".into());
    }
    Ok(())
}

fn read_admission_error(reason: String) -> String {
    if renewal_contention(&reason) { READ_ADMISSION_EXPIRED.to_owned() } else { reason }
}

/// The request identity of a command-connection read: its method and
/// parameters (the channel adds the timestamp and the signature).
fn ws_request_hash(method: crate::network::command::WsMethod, params: &BTreeMap<String, String>) -> Result<String> {
    fingerprint(&(method.name(), params))
}
impl AsyncReads {
    /// Independent reads in flight at once, at most `capacity` (at least 1);
    /// each is admitted, reserved and journaled on its own.
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Self {
            pending: Vec::new(),
            completed_id: None,
            capacity: capacity.max(1),
            ws_worker: TaskPool::new("account-read-ws"),
            rest_worker: TaskPool::new("recovery-read"),
            collect_only: false,
        }
    }
    pub(crate) fn set_collect_only(&mut self, collect_only: bool) {
        self.collect_only = collect_only;
    }
    pub(crate) fn collect_only(&self) -> bool {
        self.collect_only
    }

    fn dispatch_pending(
        &mut self, engine: &mut Engine, pending: PendingRead, task: impl FnOnce() + Send + 'static,
    ) -> Result<Response> {
        let kind = pending.kind;
        let started = if kind.reads_only() {
            // settle() bounds total admitted work, including abandoned reads.
            // Separate transports so a slow REST request cannot block WS reads.
            let ws = kind == Kind::WsAccountRead;
            let concurrent = 1 + self.pending.iter().filter(|p|
                p.kind.reads_only() && (p.kind == Kind::WsAccountRead) == ws
            ).count();
            let pool = if ws { &mut self.ws_worker } else { &mut self.rest_worker };
            pool.dispatch(task, concurrent)
        } else {
            // A protective write must never queue behind reads.
            std::thread::Builder::new().name("protective-service".into()).spawn(move || {
                crate::model_lifecycle::placement::leave_event_core();
                task()
            }).map(|_| ()).map_err(|_| "unable to start protective service worker".to_owned())
        };
        if let Err(reason) = started {
            engine.apply(Event::ServiceResult { id: pending.id, evidence_hash: None })?;
            return Err(reason);
        }
        self.pending.push(pending);
        Err(READ_PENDING.into())
    }

    /// Whether a command-connection read of `method` with `params`
    /// (`poll_ws`) is in flight.
    pub(crate) fn ws_in_flight(
        &self,
        method: crate::network::command::WsMethod,
        params: &BTreeMap<String, String>,
    ) -> Result<bool> {
        let request_hash = ws_request_hash(method, params)?;
        Ok(self.pending.iter().any(|p| p.request_hash == request_hash))
    }
    /// Whether `wire` would start a new read (none of it is in flight).
    pub(crate) fn needs_admission(&self, wire: &WireRequest) -> Result<bool> {
        let request_hash = fingerprint(wire)?;
        Ok(!self.pending.iter().any(|p| p.request_hash == request_hash))
    }
    pub(crate) fn cancel_unsent(&self) {
        for pending in &self.pending {
            let _ = pending.permit.compare_exchange(
                0,
                2,
                std::sync::atomic::Ordering::SeqCst,
                std::sync::atomic::Ordering::SeqCst,
            );
        }
    }
    pub(crate) fn abandon(&mut self, engine: &mut Engine) -> Result<()> {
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
        Ok(())
    }
    pub(crate) fn completed_id(&self) -> Option<u64> {
        self.completed_id
    }
    pub(crate) fn write_pending(&self) -> bool {
        self.pending_write_kind().is_some()
    }
    pub(crate) fn pending_write_kind(&self) -> Option<Kind> {
        self.pending.iter().find_map(|pending| {
            (!pending.kind.is_query()).then_some(pending.kind)
        })
    }
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn poll(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        wire: &WireRequest,
        private: bool,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &crate::driver::Clock,
        write: Option<WriteAuthority>,
    ) -> Result<Response> {
        let request_hash = fingerprint(wire)?;
        if let Some(response) = self.settle(engine, &request_hash, &options, clock)? {
            return Ok(response);
        }
        {
            binding.bind_engine(engine)?;
            if client.venue != binding.venue || client.environment != binding.environment {
                return Err("service transport environment mismatch".into());
            }
            let timeout_ns = read_timeout_ns(&options, client.timeout())?;
            let now = clock.now_ns()?;
            let admitted_at = std::time::Instant::now();
            let deadline = admitted_at.checked_add(std::time::Duration::from_nanos(options.maximum_admission_ns))
                .ok_or("read deadline overflow")?;
            let completion_deadline = deadline.checked_add(std::time::Duration::from_nanos(timeout_ns))
                .ok_or("service completion deadline overflow")?;
            let guard = options.authority.guard(
                options.owner,
                options.term,
                &clock.fencing_sample()?,
                timeout_ns,
            ).map_err(|reason| if write.is_none() { read_admission_error(reason) } else { reason })?;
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
                Some(engine.state().renewal_health_deadline(now, options.maximum_admission_ns, false)?
                    .ok_or(RENEWAL_PROOF_EXPIRED)?)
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
            let credentials = private.then(|| credentials.clone());
            // The whole market's rules are checked against the binding by
            // the worker that reads them (`instrument::OfficialRules`).
            let rules = (wire.path == "/fapi/v1/exchangeInfo").then(|| binding.clone());
            let maximum_response_bytes = options.maximum_response_bytes;
            let wire = wire.clone();
            let timestamp = options.timestamp_ms;
            let (pending, sender) = PendingRead::new(&options, kind, id, request_hash, completion_deadline);
            let worker_permit = pending.permit.clone();
            // Reads cannot mutate venue state. Do not hold the authority file
            // lock across slow network I/O and thereby prevent lease renewal.
            drop(guard);
            let read_authority = write.is_none().then(|| (
                (*options.authority).clone(), options.owner.to_owned(), options.term, clock.clone(),
            ));
            let worker = move || {
                let result = (|| {
                    if std::time::Instant::now() >= deadline {
                        Err(if write.is_none(){READ_ADMISSION_EXPIRED}else{"write admission expired"}.into())
                    } else {
                        let _guard = if let Some(proof) = write {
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
                        // A queued REST query may outlive the term that admitted it.
                        // Bind the final permit, then release the file lock before network I/O.
                        let read_guard = if let Some((authority, owner, term, clock)) = read_authority {
                            let sample = clock.fencing_sample()?;
                            let guard = authority.guard(&owner, term, &sample, 0).map_err(read_admission_error)?;
                            let final_sample = clock.fencing_sample()?;
                            if final_sample.epoch != guard.lease.epoch || final_sample.lower_ns < sample.upper_ns
                                || final_sample.upper_ns >= guard.lease.valid_until_ns
                            {
                                return Err("read authority expired before REST handoff".into());
                            }
                            Some(guard)
                        } else { None };
                        if std::time::Instant::now() >= deadline {
                            if read_guard.is_some() { return Err(READ_ADMISSION_EXPIRED.into()); }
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
                        drop(read_guard);
                        client.request(
                            &wire.method,
                            &wire.path,
                            &wire.parameters,
                            credentials.as_ref(),
                            timestamp,
                        )
                    }
                })();
                // Lateness is the reply's, not the preparation's.
                let arrived = std::time::Instant::now();
                let answer = result.map(|response: Response| {
                    Answer::prepare(id, response, maximum_response_bytes, rules.as_ref())
                });
                let _ = sender.send((answer, arrived));
            };
            // The atomic account snapshot already includes the attempt.
            // Only read completions may wait for the next snapshot.
            if !kind.reads_only() {
                engine.commit_pending()?;
            }
            self.dispatch_pending(engine, pending, worker)
        }
    }

    /// An account snapshot read (`v2/account.status` or
    /// `v2/account.position`, `Kind::WsAccountRead`) on the ordinary command
    /// connection, with the bounds, authority check, durable admission and
    /// evidence of a REST read (`poll`): one read in flight per request,
    /// `READ_PENDING` until it is answered, then the answer as the response
    /// the REST read would have produced (`command_link::response_of`: the
    /// `result` as the body, the counts its `rateLimits` report in the
    /// WebSocket API's own weight pool). A read is never resent: an
    /// unanswered or unsent one is `WS_READ_FAILED`, a failed cycle the
    /// next light refresh retries (`driver::recovery_cycle_failed`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn poll_ws(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        method: crate::network::command::WsMethod,
        params: BTreeMap<String, String>,
        io: &std::sync::Arc<crate::network::command::CommandIo>,
        timeout: std::time::Duration,
        options: DispatchOptions<'_>,
        clock: &crate::driver::Clock,
    ) -> Result<Response> {
        use crate::network::command::{CommandWrite, WsMethod};
        if !matches!(method, WsMethod::AccountStatus | WsMethod::AccountPosition) {
            return Err("not an account snapshot read".into());
        }
        let request_hash = ws_request_hash(method, &params)?;
        if let Some(response) = self.settle(engine, &request_hash, &options, clock)? {
            return Ok(response);
        }
        binding.bind_engine(engine)?;
        let timeout_ns = read_timeout_ns(&options, timeout)?;
        let now = clock.now_ns()?;
        let admitted_at = std::time::Instant::now();
        // The authority of every venue read: a process taken over sends
        // nothing. A read cannot change venue state, so the lease is not
        // held over the network wait.
        let guard = options.authority.guard(options.owner, options.term, &clock.fencing_sample()?, timeout_ns)
            .map_err(read_admission_error)?;
        let id = engine.state().last_service_id.checked_add(1).ok_or("service id overflow")?;
        let kind = Kind::WsAccountRead;
        let deadline = admitted_at
            .checked_add(std::time::Duration::from_nanos(options.maximum_admission_ns))
            .ok_or("read deadline overflow")?;
        let completion_deadline = deadline
            .checked_add(timeout)
            .ok_or("service completion deadline overflow")?;
        let write = CommandWrite {
            command_id: 0,
            attempt: id,
            method,
            params,
            deadline_ns: now.checked_add(timeout_ns).ok_or("read deadline overflow")?,
        };
        engine.apply(Event::ServiceAttempt(Attempt {
            id,
            kind,
            request_hash: request_hash.clone(),
            now_ns: now,
            accounting_time: options.accounting_time,
        }))?;
        drop(guard);
        let maximum_response_bytes = options.maximum_response_bytes;
        let (pending, sender) = PendingRead::new(&options, kind, id, request_hash, completion_deadline);
        let worker_permit = pending.permit.clone();
        let worker_io = std::sync::Arc::clone(io);
        let authority = (*options.authority).clone();
        let owner = options.owner.to_owned();
        let term = options.term;
        let worker = move || {
            let result = (|| {
                if std::time::Instant::now() >= deadline {
                    return Err(READ_ADMISSION_EXPIRED.into());
                }
                let handoff = worker_io
                    .send_read(write, &authority, &owner, term, || {
                        if std::time::Instant::now() >= deadline {
                            return Err(READ_ADMISSION_EXPIRED.into());
                        }
                        worker_permit.compare_exchange(
                            0, 1, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst,
                        ).map(|_| ()).map_err(|_| "service permit revoked before write".into())
                    })
                    .map_err(|refused| format!("{WS_READ_FAILED}: not sent: {refused:?}"))?;
                let event = worker_io.wait(&handoff, completion_deadline);
                let timing = match &event {
                    Some(crate::network::command::CommandEvent::Accepted {
                        epoch, request_id, receive_ns, after_unknown: false, ..
                    }) if *epoch == handoff.epoch && request_id == &handoff.request_id
                        && handoff.sent_ns >= now && *receive_ns > handoff.sent_ns
                        && *receive_ns - now < timeout_ns =>
                        Some(ChannelTiming { sent_ns: handoff.sent_ns, receive_ns: *receive_ns, timeout_ns }),
                    _ => None,
                };
                crate::command_link::response_of(event)
                    .map(|response| (response, timing))
                    .map_err(|reason| format!("{WS_READ_FAILED}: {reason}"))
            })();
            let arrived = std::time::Instant::now();
            let answer = result.map(|(response, timing)| {
                let mut answer = Answer::prepare(id, response, maximum_response_bytes, None);
                answer.channel_timing = timing;
                answer
            });
            let _ = sender.send((answer, arrived));
        };
        self.dispatch_pending(engine, pending, worker)
    }

    /// A discarded wave may still report a throttle or account lock.
    /// Collect it even if no new recovery cycle is due yet.
    pub(crate) fn collect_abandoned(&mut self, engine: &mut Engine) -> Result<bool> {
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
                Ok((Ok(answer), _)) => {
                    crate::execution::record_restrictions(engine, &answer.response)?;
                    persist_response(engine, pending.kind, answer.record)?;
                }
                Ok((Err(_), _)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            }
            self.pending.remove(index);
            ended = true;
        }
        Ok(ended)
    }

    /// The read `request_hash` names, when one is in flight: its answer
    /// (committed, its counts booked, its service result recorded), or
    /// `READ_PENDING`. Ok(None): none is in flight and a new one may start.
    fn settle(
        &mut self,
        engine: &mut Engine,
        request_hash: &str,
        options: &DispatchOptions<'_>,
        clock: &crate::driver::Clock,
    ) -> Result<Option<Response>> {
        if self.collect_abandoned(engine)? || self.pending.iter().any(|p| p.abandoned) {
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
                Ok(Answer { response, record, channel_timing }) => {
                    if record.is_err() {
                        crate::execution::record_restrictions(engine, &response)?;
                    }
                    persist_response(engine, pending.kind, record)?;
                    let retired = !engine.state().services.contains_key(&pending.id);
                    let complete = response.derived.as_ref().is_some_and(|d| d.accepted);
                    // A successful WS account read has its own correlated
                    // transport timestamp. Never substitute worker wakeup
                    // time for missing or out-of-window venue evidence.
                    let late = if pending.kind == Kind::WsAccountRead && complete {
                        channel_timing.is_none()
                    } else {
                        arrived >= pending.completion_deadline
                    };
                    if retired || late {
                        crate::execution::record_restrictions(engine, &response)?;
                    }
                    if retired {
                        if pending.kind.is_query() { return Err(QUERY_LATE.into()); }
                        return Err("service response arrived after its reservation retired".into());
                    }
                    if late {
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
                    if pending.owner != options.owner || pending.term != options.term {
                        crate::execution::record_restrictions(engine, &response)?;
                        return Err("service response belongs to a different authority term".into());
                    }
                    match check_response_authority(options.authority, &pending.owner, pending.term, clock) {
                        Ok(()) => {},
                        Err(reason) => {
                            crate::execution::record_restrictions(engine, &response)?;
                            // The answer has already left the receiver. A busy
                            // renewal cannot justify using it or leaking its slot.
                            if pending.kind.is_query() && renewal_contention(&reason) {
                                engine.apply(Event::ServiceResult { id: pending.id, evidence_hash: None })?;
                                return Err(QUERY_LATE.into());
                            }
                            return Err(reason);
                        }
                    }
                    crate::execution::record_usage(
                        engine,
                        &response,
                        pending.accounting_time,
                        Some(format!("service/{}", pending.id)),
                    )?;
                    if complete && let Some(timing) = channel_timing {
                        engine.apply(Event::WsAccountAnswered {
                            id: pending.id,
                            evidence_hash: response.body_sha256(),
                            sent_ns: timing.sent_ns,
                            receive_ns: timing.receive_ns,
                            timeout_ns: timing.timeout_ns,
                        })?;
                    } else if pending.kind.is_query() || !complete {
                        engine.apply(Event::ServiceResult {
                            id: pending.id,
                            evidence_hash: complete.then(|| response.body_sha256()),
                        })?;
                    }
                    if !complete {
                        let absent = pending.kind.is_query() && response.complete && response.status == 400
                            && response.json("invalid order refusal").ok()
                                .and_then(|body| body.get("code")?.as_i64()) == Some(BINANCE_NO_SUCH_ORDER);
                        return Err(if absent { ORDER_ABSENT } else { QUERY_REJECTED }.into());
                    }
                    Ok(Some(response))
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
            Ok(None)
        }
    }
}

fn read_timeout_ns(options: &DispatchOptions<'_>, timeout: std::time::Duration) -> Result<u64> {
    let timeout_ns = u64::try_from(timeout.as_nanos()).map_err(|_| "read timeout overflow")?;
    let timeout_ms = u64::try_from(timeout.as_millis()).map_err(|_| "timeout overflow")?;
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
    Ok(timeout_ns)
}
