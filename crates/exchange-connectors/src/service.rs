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
        return Err("query incomplete/rejected; recovery remains blocked".into());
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
