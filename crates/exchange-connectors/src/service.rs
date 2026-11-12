//! Budgeted reads and deadman writes share the order WAL and fencing authority.
use crate::{
    Result, Venue,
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
    let (path, parameters) = match binding.venue {
        Venue::Kraken => {
            if !countdown_ms.is_multiple_of(1000) || countdown_ms / 1000 > u64::from(u32::MAX) {
                return Err("Kraken deadman requires whole uint32 seconds".into());
            }
            (
                "/derivatives/api/v3/cancelallordersafter",
                BTreeMap::from([("timeout".into(), (countdown_ms / 1000).to_string())]),
            )
        }
        Venue::Binance => (
            "/fapi/v1/countdownCancelAll",
            BTreeMap::from([
                (
                    "symbol".into(),
                    binding.contract.identity.instrument.clone(),
                ),
                ("countdownTime".into(), countdown_ms.to_string()),
            ]),
        ),
    };
    Ok(WireRequest {
        method: "POST".into(),
        path: path.into(),
        parameters,
    })
}
fn iso_ns(v: &serde_json::Value) -> Result<i128> {
    let s = v.as_str().ok_or("missing server time")?;
    time::OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339)
        .map(|t| t.unix_timestamp_nanos())
        .map_err(|_| "invalid server time".into())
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
    let valid = match binding.venue {
        Venue::Kraken => {
            v["result"] == "success"
                && iso_ns(&v["status"]["triggerTime"])? - iso_ns(&v["status"]["currentTime"])?
                    == i128::from(countdown_ms) * 1_000_000
        }
        Venue::Binance => {
            v["symbol"].as_str() == Some(&binding.contract.identity.instrument)
                && v["countdownTime"]
                    .as_u64()
                    .or_else(|| v["countdownTime"].as_str().and_then(|s| s.parse().ok()))
                    == Some(countdown_ms)
        }
    };
    if !valid {
        return Err("deadman receipt does not match requested countdown/scope".into());
    }
    Ok(())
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
            let throttled = matches!(response.status, 418 | 429)
                || serde_json::from_slice::<serde_json::Value>(&response.body)
                    .ok()
                    .is_some_and(|v| v["error"] == "apiLimitExceeded");
            if throttled {
                engine.apply(Event::RequestCooldown {
                    until_server_ms: response
                        .retry_after_seconds
                        .and_then(|s| s.checked_mul(1000))
                        .and_then(|d| options.accounting_time.upper_ms.checked_add(d))
                        .unwrap_or(u64::MAX),
                })?;
            }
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
    let (wire, private) =
        client.query_wire(query, &binding.contract.identity.instrument, client_id)?;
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
    pager: &mut crate::history::Pager,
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

/// Exactly one read can be in flight. Workers own only transport inputs; every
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
}
#[derive(Default)]
pub(crate) struct AsyncReads {
    pending: Option<PendingRead>,
    completed_id: Option<u64>,
}
pub(crate) const READ_PENDING: &str = "recovery read pending";
impl AsyncReads {
    pub fn needs_admission(&self) -> bool {
        self.pending.is_none()
    }
    pub fn cancel_unsent(&self) {
        if let Some(pending) = &self.pending {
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
        if let Some(pending) = &mut self.pending
            && !pending.abandoned
        {
            engine.apply(Event::ServiceResult {
                id: pending.id,
                evidence_hash: None,
            })?;
            pending.abandoned = true;
        }
        Ok(())
    }
    pub fn completed_id(&self) -> Option<u64> {
        self.completed_id
    }
    pub fn write_pending(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|p| p.kind == Kind::Deadman)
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
        if let Some(pending) = &self.pending {
            if pending.abandoned {
                match pending.receiver.try_recv() {
                    Err(std::sync::mpsc::TryRecvError::Empty) => return Err(READ_PENDING.into()),
                    _ => {
                        self.pending = None;
                        return Err(READ_PENDING.into());
                    }
                }
            }
            if pending.request_hash != request_hash {
                return Err("recovery read changed while in flight".into());
            }
            let result = match pending.receiver.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return Err(READ_PENDING.into()),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    Err("recovery read worker lost".into())
                }
            };
            let pending = self.pending.take().ok_or("read absent")?;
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
                    if matches!(response.status, 418 | 429)
                        || serde_json::from_slice::<serde_json::Value>(&response.body)
                            .ok()
                            .is_some_and(|v| v["error"] == "apiLimitExceeded")
                    {
                        engine.apply(Event::RequestCooldown {
                            until_server_ms: response
                                .retry_after_seconds
                                .and_then(|s| s.checked_mul(1000))
                                .and_then(|d| pending.accounting_upper_ms.checked_add(d))
                                .unwrap_or(u64::MAX),
                        })?;
                    }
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
            std::thread::Builder::new()
                .name("recovery-read".into())
                .spawn(move || {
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
                })
                .map_err(|_| "unable to start recovery read worker")?;
            self.pending = Some(PendingRead {
                abandoned: false,
                kind,
                id,
                request_hash,
                accounting_upper_ms: options.accounting_time.upper_ms,
                receiver,
                permit,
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
            serde_json::from_str(include_str!("../../../examples/kraken-service.json")).unwrap();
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
            pending: Some(PendingRead {
                abandoned: false,
                kind: Kind::Query,
                id: 1,
                request_hash: fingerprint(&wire).unwrap(),
                accounting_upper_ms: 1000,
                receiver,
                permit: std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0)),
            }),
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
        reads.pending.as_mut().unwrap().abandoned = true;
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
        assert!(reads.pending.is_none());
        assert_eq!(engine.state().sequence, sequence);
    }
}
