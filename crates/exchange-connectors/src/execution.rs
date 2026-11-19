//! The concrete socket sender is private. All mutations use mm-core's WAL/fencing gate.
use crate::{
    Environment, Result, Venue,
    auth::Credentials,
    hash,
    rest::{Client, Response},
    wire_decimal,
};
use mm_core::{
    contracts::Contract,
    engine::{CommandStatus, Engine, Event, Receipt, ReceiptOutcome, State},
    fencing::Authority,
    handoff::{self, MonotonicClock},
    joint::{
        control::{Action, Command},
        controller::fingerprint,
    },
    request_budget::TimeRange,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Binding {
    pub venue: Venue,
    pub environment: Environment,
    pub contract: Contract,
    /// Stable unique deployment identifier; must persist with this account WAL.
    pub deployment: String,
}
impl Binding {
    pub fn validate(&self) -> Result<()> {
        self.contract.validate()?;
        crate::validate_symbol(&self.contract.identity.instrument)?;
        if self.contract.identity.venue != self.venue.name() || self.deployment.is_empty() {
            return Err("incomplete adapter binding".into());
        }
        let symbol = &self.contract.identity.instrument;
        if !symbol.ends_with("USDC") || self.contract.identity.settlement_currency != "USDC" {
            return Err("unsupported linear perpetual product".into());
        }
        Ok(())
    }
    pub fn check_state(&self, state: &State) -> Result<()> {
        self.validate()?;
        // Equal values serialize identically, so the per-record check needs
        // no hashing; only unequal values are compared by wire identity.
        if self.contract != state.config.contract
            && fingerprint(&self.contract)? != fingerprint(&state.config.contract)?
        {
            return Err("adapter/core contract mismatch".into());
        }
        if let Some(persisted) = &state.adapter_binding
            && self.adapter_fingerprint()? != *persisted
        {
            return Err("adapter/core deployment binding mismatch".into());
        }
        Ok(())
    }
    fn adapter_fingerprint(&self) -> Result<String> {
        fingerprint(&(
            self.venue,
            self.environment,
            &self.deployment,
            &self.contract.identity.account,
            &self.contract.identity.instrument,
        ))
    }
    /// Stable through amendments, unique across environment/account/deployment.
    pub fn client_id(&self, order_id: u64) -> Result<String> {
        let namespace = hash(
            serde_json::to_string(&(
                self.venue,
                self.environment,
                &self.contract.identity.account,
                &self.contract.identity.instrument,
                &self.deployment,
            ))
            .map_err(|e| e.to_string())?
            .as_bytes(),
        );
        Ok(format!("mm{}{:016x}", &namespace[..16], order_id))
    }
    pub fn bind_engine(&self, engine: &mut Engine) -> Result<()> {
        self.check_state(engine.state())?;
        let fingerprint = self.adapter_fingerprint()?;
        if engine.state().adapter_binding.as_ref() != Some(&fingerprint) {
            engine.apply(Event::BindAdapter { fingerprint })?;
        }
        Ok(())
    }
    pub fn order_id(&self, client_id: &str) -> Result<u64> {
        if client_id.len() != 34 || !client_id.is_ascii() {
            return Err("foreign client order id".into());
        }
        let id =
            u64::from_str_radix(&client_id[18..], 16).map_err(|_| "invalid client order id")?;
        if self.client_id(id)? != client_id {
            return Err("foreign client order namespace".into());
        }
        Ok(id)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireRequest {
    pub method: String,
    pub path: String,
    pub parameters: BTreeMap<String, String>,
}
/// Pure preparation is reviewable offline. It grants no network authority.
pub fn prepare(binding: &Binding, state: &State, command: &Command) -> Result<WireRequest> {
    binding.check_state(state)?;
    let intent = state
        .commands
        .get(&command.id)
        .ok_or("command not durable")?;
    if fingerprint(&intent.command)? != fingerprint(command)? {
        return Err("changed durable command".into());
    }
    let u = binding.contract.units();
    let caps = &binding.contract.capabilities;
    let mut p = BTreeMap::new();
    let qty = |q: i64| {
        wire_decimal(
            q.checked_mul(u.lot).ok_or("wire quantity overflow")?,
            u.quantity_decimals,
        )
    };
    let price = |v: i64| {
        wire_decimal(
            v.checked_mul(u.tick).ok_or("wire price overflow")?,
            u.price_decimals,
        )
    };
    let (method, path) = match &command.action {
        Action::Cancel { key } => {
            if !caps.cancel {
                return Err("cancel capability missing".into());
            }
            p.insert("origClientOrderId".into(), binding.client_id(key.id)?);
            p.insert(
                "symbol".into(),
                binding.contract.identity.instrument.clone(),
            );
            ("DELETE", "/fapi/v1/order")
        }
        Action::Post {
            key,
            side,
            price: limit,
            lots,
        } => {
            if !caps.post_only {
                return Err("post-only capability missing".into());
            }
            p.insert("newClientOrderId".into(), binding.client_id(key.id)?);
            p.insert("type".into(), "LIMIT".into());
            p.insert("timeInForce".into(), "GTX".into());
            order_fields(&mut p, binding, *side, qty(*lots)?, Some(price(*limit)?));
            ("POST", "/fapi/v1/order")
        }
        Action::Amend {
            key,
            price: limit,
            total_lots,
            ..
        } => {
            if !caps.amend_loses_priority {
                return Err("amend capability missing".into());
            }
            let order = state.orders.get(&key.id).ok_or("missing amend order")?;
            p.insert("origClientOrderId".into(), binding.client_id(key.id)?);
            order_fields(
                &mut p,
                binding,
                i8::try_from(order.order.side).map_err(|_| "invalid side")?,
                qty(*total_lots)?,
                Some(price(*limit)?),
            );
            ("PUT", "/fapi/v1/order")
        }
        Action::Reduce { side, lots, limit } => {
            if (limit.is_some() && !caps.reduce_only_limit)
                || (limit.is_none() && !caps.reduce_only_market)
            {
                return Err("reduce capability missing".into());
            }
            p.insert("newClientOrderId".into(), binding.client_id(command.id)?);
            p.insert("reduceOnly".into(), "true".into());
            p.insert(
                "type".into(),
                match limit.is_some() {
                    true => "LIMIT",
                    false => "MARKET",
                }
                .into(),
            );
            if limit.is_some() {
                p.insert("timeInForce".into(), "IOC".into());
            }
            order_fields(
                &mut p,
                binding,
                *side,
                qty(*lots)?,
                limit.map(price).transpose()?,
            );
            ("POST", "/fapi/v1/order")
        }
    };
    Ok(WireRequest {
        method: method.into(),
        path: path.into(),
        parameters: p,
    })
}
fn order_fields(
    p: &mut BTreeMap<String, String>,
    b: &Binding,
    side: i8,
    qty: String,
    price: Option<String>,
) {
    p.insert(
        "side".into(),
        match side {
            1 => "BUY",
            _ => "SELL",
        }
        .into(),
    );
    p.insert("symbol".into(), b.contract.identity.instrument.clone());
    p.insert("quantity".into(), qty);
    if let Some(price) = price {
        p.insert("price".into(), price);
    }
}
#[cfg(feature = "live-orders")]
struct Sender<'a> {
    client: &'a Client,
    credentials: &'a Credentials,
    command_hash: String,
    wire: WireRequest,
    timestamp_ms: u64,
    response: Option<Response>,
}
#[cfg(feature = "live-orders")]
impl handoff::Sender for Sender<'_> {
    fn send_once(&mut self, command: &Command) -> Result<handoff::Response> {
        if fingerprint(command)? != self.command_hash {
            return Err("durable command changed".into());
        }
        // The handoff journaled the attempt before calling: durable, then
        // the network write, then its receipt (§12.3).
        crate::stage_marks::stamp(crate::stage_marks::Mark::Durable);
        crate::stage_marks::stamp(crate::stage_marks::Mark::Send);
        let response = self.client.request(
            &self.wire.method,
            &self.wire.path,
            &self.wire.parameters,
            Some(self.credentials),
            self.timestamp_ms,
        );
        crate::stage_marks::stamp(crate::stage_marks::Mark::Ack);
        let response = response?;
        let payload = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
        self.response = Some(response);
        // Partial bodies/headers are still durable transport evidence; the
        // outcome classifier keeps incomplete responses UNKNOWN.
        Ok(handoff::Response {
            evidence_hash: hash(&payload),
            payload,
        })
    }
}
pub struct DispatchOptions<'a> {
    pub accounting_time: TimeRange,
    pub maximum_admission_ns: u64,
    pub maximum_response_bytes: usize,
    pub authority: &'a Authority,
    pub owner: &'a str,
    pub term: u64,
    pub timestamp_ms: u64,
}
#[cfg(feature = "live-orders")]
pub fn dispatch(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<handoff::Outcome> {
    dispatch_with_observer(
        engine,
        binding,
        id,
        client,
        credentials,
        options,
        clock,
        |_| {},
    )
}

/// Dispatch while allowing the canonical Session to capture observation
/// content after a response is durable but before it changes order state.
/// This keeps model labels tied to pre-batch facts without moving policy into
/// the transport layer.
#[cfg(feature = "live-orders")]
#[allow(clippy::too_many_arguments)] // observer is deliberately call-scoped around one venue receipt
pub(crate) fn dispatch_with_observer(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
    mut before_receipt: impl FnMut(&Engine),
) -> Result<handoff::Outcome> {
    binding.check_state(engine.state())?;
    if client.venue != binding.venue || client.environment != binding.environment {
        return Err("transport environment mismatch".into());
    }
    let duration = u64::try_from(client.timeout().as_millis()).map_err(|_| "timeout overflow")?;
    if options.timestamp_ms < options.accounting_time.lower_ms
        || options
            .timestamp_ms
            .checked_add(options.maximum_admission_ns.div_ceil(1_000_000))
            .and_then(|time| time.checked_add(duration))
            .is_none_or(|t| t > options.accounting_time.upper_ms)
    {
        return Err("signing time outside request accounting interval".into());
    }
    let timeout_ns = u64::try_from(client.timeout().as_nanos()).map_err(|_| "timeout overflow")?;
    if options.maximum_admission_ns < timeout_ns {
        return Err("fencing write budget shorter than transport timeout".into());
    }
    let expires = engine
        .state()
        .commands
        .get(&id)
        .ok_or("missing durable command")?
        .expires_ns;
    let latest = clock
        .now_ns()?
        .checked_add(options.maximum_admission_ns)
        .and_then(|t| t.checked_add(timeout_ns))
        .ok_or("transport deadline overflow")?;
    if latest >= expires {
        return Err("intent cannot cover bounded socket write".into());
    }
    binding.bind_engine(engine)?;
    let command = &engine
        .state()
        .commands
        .get(&id)
        .ok_or("missing durable command")?
        .command;
    if matches!(command.action, Action::Post { .. } | Action::Amend { .. }) {
        return Err("risk-increasing writes require the watchdog-bound asynchronous driver".into());
    }
    let registry = crate::registry::default_registry();
    let adapter = registry
        .get(binding.venue.name())
        .ok_or("no execution adapter for bound venue")?;
    let adapter_capabilities = adapter.capabilities(binding)?;
    ensure_capabilities(binding, &adapter_capabilities)?;
    let wire = adapter.prepare(binding, engine.state(), command)?;
    let mut sender = Sender {
        client,
        credentials,
        command_hash: fingerprint(command)?,
        wire,
        timestamp_ms: options.timestamp_ms,
        response: None,
    };
    let mut outcome = handoff::dispatch(
        engine,
        id,
        options.accounting_time,
        handoff::Bounds {
            maximum_admission_ns: options.maximum_admission_ns,
            maximum_response_bytes: options.maximum_response_bytes,
        },
        handoff::AuthorityContext {
            authority: options.authority,
            owner: options.owner,
            term: options.term,
        },
        clock,
        &mut sender,
    )?;
    if let (Some(response), Some(evidence)) = (sender.response, &outcome.response) {
        record_usage(engine, &response, options.accounting_time)?;
        if outcome.uncertainty.is_none() && awaiting_response(engine, id) {
            before_receipt(engine);
            outcome.uncertainty = settle(engine, binding, id, &response, &evidence.evidence_hash);
            if outcome.uncertainty.is_some() {
                engine.apply(Event::Timeout { command_id: id })?;
            }
        }
    }
    Ok(outcome)
}

/// Offline connector builds preserve the dispatch contract for shared
/// scheduler code but cannot submit a signed write.
#[cfg(not(feature = "live-orders"))]
pub fn dispatch(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
) -> Result<handoff::Outcome> {
    let _ = (engine, binding, id, client, credentials, options, clock);
    Err("live order transport is disabled in this build".into())
}

#[cfg(not(feature = "live-orders"))]
#[allow(clippy::too_many_arguments)] // keep the live and disabled transport signatures aligned
pub(crate) fn dispatch_with_observer(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    client: &Client,
    credentials: &Credentials,
    options: DispatchOptions<'_>,
    clock: &mut impl MonotonicClock,
    before_receipt: impl FnMut(&Engine),
) -> Result<handoff::Outcome> {
    let _ = before_receipt;
    dispatch(engine, binding, id, client, credentials, options, clock)
}

#[cfg(feature = "live-orders")]
fn ensure_capabilities(
    binding: &Binding,
    supported: &mm_core::contracts::Capabilities,
) -> Result<()> {
    let required = &binding.contract.capabilities;
    if (required.post_only && !supported.post_only)
        || (required.cancel && !supported.cancel)
        || (required.amend_loses_priority && !supported.amend_loses_priority)
        || (required.reduce_only_limit && !supported.reduce_only_limit)
        || (required.reduce_only_market && !supported.reduce_only_market)
    {
        return Err("bound contract requests a capability unsupported by its adapter".into());
    }
    Ok(())
}
/// What a response says about the venue's request limits, booked before
/// anything else: a rate-limit answer blocks every further request until its
/// cooldown ends, and reported usage counters (Binance `X-MBX-*` headers)
/// raise the budget dimensions named after them. `time` bounds the server
/// time at which the response was produced. Counters with no budget
/// dimension of that name and window are not booked.
pub(crate) fn record_usage(
    engine: &mut Engine,
    response: &Response,
    time: TimeRange,
) -> Result<()> {
    if let Some(throttle) = response.throttle() {
        engine.apply(Event::RequestThrottled {
            upper_server_ms: time.upper_ms,
            retry_after_ms: throttle.retry_after_ms,
            ban: throttle.ban,
        })?;
    } else if (200..300).contains(&response.status) {
        settle_throttle(engine, time.lower_ms)?;
    }
    let limits = &engine.state().requests.budget.limits;
    let used: BTreeMap<String, u64> = response
        .counters
        .iter()
        .filter(|(name, _)| {
            limits.get(*name).map(|l| l.window_ms) == crate::rest::counter_window_ms(name)
        })
        .map(|(name, used)| (name.clone(), *used))
        .collect();
    if !used.is_empty() {
        engine.apply(Event::RequestObserved { time, used })?;
    }
    Ok(())
}
/// A successful response produced no earlier than `lower_server_ms`: once
/// the cooldown of a throttle has ended, the throttle streak is over.
pub(crate) fn settle_throttle(engine: &mut Engine, lower_server_ms: u64) -> Result<()> {
    let budget = &engine.state().requests.budget;
    if budget.throttle_streak > 0 && lower_server_ms >= budget.blocked_until_ms {
        engine.apply(Event::RequestThrottleSettled { lower_server_ms })?;
    }
    Ok(())
}
fn awaiting_response(engine: &Engine, id: u64) -> bool {
    engine
        .state()
        .commands
        .get(&id)
        .is_some_and(|i| i.status == CommandStatus::Attempted)
}
/// Books what the exchange said about a delivered write (see `outcome`).
/// A stated refusal releases the command in this step; a stated acceptance
/// confirms it. Returns the reason when neither is proven: the caller must
/// then mark the command unknown, which keeps its risk and forbids resending.
pub(crate) fn settle(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    response: &Response,
    evidence_hash: &str,
) -> Option<String> {
    use crate::outcome::{Operation, Verdict, classify, disputes_position};
    let state = engine.state();
    let action = &state.commands.get(&id)?.command.action;
    let mut disputed = false;
    let receipt = match classify(binding, Operation::of(action), response) {
        Verdict::NotExecuted(rule) => {
            disputed = matches!(action, Action::Reduce { .. }) && disputes_position(&rule);
            Ok(refusal(id, evidence_hash.into()))
        }
        // An immediate order is only complete with its executions and final
        // state; the acknowledgement alone would leave it looking live.
        Verdict::Accepted(_) if matches!(action, Action::Reduce { .. }) => {
            Err("reduce acknowledgement awaits execution evidence".into())
        }
        Verdict::Accepted(order) => {
            crate::reconcile::receipt(binding, state, id, &order, state.clock_ns).map(|mut r| {
                r.evidence = evidence_hash.into();
                r
            })
        }
        Verdict::Unknown(reason) => Err(reason),
    };
    receipt
        .and_then(|r| engine.apply(Event::Receipt(r)))
        .and_then(|_| {
            // Released, but the position is reconciled before the next reduce.
            if disputed {
                let now_ns = engine.state().clock_ns;
                engine.apply(Event::ReduceRefused {
                    command_id: id,
                    now_ns,
                })?;
            }
            Ok(())
        })
        .err()
}
fn refusal(command_id: u64, evidence: String) -> Receipt {
    Receipt {
        command_id,
        outcome: ReceiptOutcome::Rejected,
        total: 0,
        filled: 0,
        terminal: false,
        evidence,
    }
}

/// `AsyncDispatch::start` refused before admitting anything: the write,
/// admitted now, could outlive its intent or the account health a post or
/// amend rests on (`write_deadline`). Not sending is the safe direction.
pub(crate) const WRITE_NOT_COVERED: &str = "intent cannot cover asynchronous bounded write";

/// The time by which a write of the prepared command `id` must complete:
/// its intent's expiry and, for a post or amend, every account health
/// deadline.
pub(crate) fn write_deadline(state: &mm_core::engine::State, id: u64) -> Result<u64> {
    let intent = state.commands.get(&id).ok_or("missing durable command")?;
    let mut deadline = intent.expires_ns;
    if matches!(
        intent.command.action,
        Action::Post { .. } | Action::Amend { .. }
    ) {
        let h = state.health.as_ref().ok_or("account health missing")?;
        deadline = [
            deadline,
            state.risk_send_deadline_ns()?,
            h.valid_until_ns,
            h.public_valid_until_ns,
            h.private_valid_until_ns,
            h.strategy_valid_until_ns,
            h.transport_valid_until_ns,
        ]
        .into_iter()
        .min()
        .ok_or("no write deadline")?;
    }
    Ok(deadline)
}

/// Whether a write admitted at `now_ns` completes, within
/// `maximum_admission_ns` and its request timeout, before `deadline`.
#[cfg(feature = "live-orders")]
pub(crate) fn write_fits(
    deadline: u64,
    now_ns: u64,
    maximum_admission_ns: u64,
    timeout_ns: u64,
) -> bool {
    now_ns
        .checked_add(maximum_admission_ns)
        .and_then(|t| t.checked_add(timeout_ns))
        .is_some_and(|t| t < deadline)
}

/// At most one bounded order write, with no Engine or WAL in the I/O worker.
/// Dropping/cancelling this handle never releases the admitted risk; only
/// `poll` does, on a stated refusal or when the worker never reached the socket.
const WRITE_PERMITTED: u8 = 0;
const WRITE_REVOKED: u8 = 1;
const WRITE_STARTED: u8 = 2;

pub struct AsyncDispatch {
    id: u64,
    binding: Binding,
    accounting_time: TimeRange,
    maximum_response_bytes: usize,
    handoff: std::sync::Arc<std::sync::atomic::AtomicU8>,
    receiver: std::sync::mpsc::Receiver<Result<Response>>,
    finished: bool,
    timeout_ns: u64,
    completion_deadline: std::time::Instant,
}
impl AsyncDispatch {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start<C: MonotonicClock + Clone + Send + 'static>(
        engine: &mut Engine,
        binding: &Binding,
        id: u64,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &mut C,
        authority_path: std::path::PathBuf,
        watchdog: Option<crate::watchdog::Readiness>,
    ) -> Result<Self> {
        #[cfg(feature = "live-orders")]
        {
            Self::start_live(
                engine,
                binding,
                id,
                client,
                credentials,
                options,
                clock,
                authority_path,
                watchdog,
            )
        }
        #[cfg(not(feature = "live-orders"))]
        {
            let _ = (
                engine,
                binding,
                id,
                client,
                credentials,
                options,
                clock,
                authority_path,
                watchdog,
            );
            Err("live order transport is disabled in this build".into())
        }
    }

    #[cfg(feature = "live-orders")]
    #[allow(clippy::too_many_arguments)]
    fn start_live<C: MonotonicClock + Clone + Send + 'static>(
        engine: &mut Engine,
        binding: &Binding,
        id: u64,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &mut C,
        authority_path: std::path::PathBuf,
        watchdog: Option<crate::watchdog::Readiness>,
    ) -> Result<Self> {
        binding.check_state(engine.state())?;
        if client.venue != binding.venue || client.environment != binding.environment {
            return Err("transport environment mismatch".into());
        }
        let timeout_ns =
            u64::try_from(client.timeout().as_nanos()).map_err(|_| "timeout overflow")?;
        let timeout_ms =
            u64::try_from(client.timeout().as_millis()).map_err(|_| "timeout overflow")?;
        if options.maximum_admission_ns < timeout_ns
            || options.maximum_response_bytes == 0
            || options.timestamp_ms < options.accounting_time.lower_ms
            || options
                .timestamp_ms
                .checked_add(options.maximum_admission_ns.div_ceil(1_000_000))
                .and_then(|time| time.checked_add(timeout_ms))
                .is_none_or(|t| t > options.accounting_time.upper_ms)
        {
            return Err("asynchronous write outside admitted resource bounds".into());
        }
        binding.bind_engine(engine)?;
        let command = &engine
            .state()
            .commands
            .get(&id)
            .ok_or("missing durable command")?
            .command;
        let wire = prepare(binding, engine.state(), command)?;
        let increasing = matches!(command.action, Action::Post { .. } | Action::Amend { .. });
        if increasing && watchdog.is_none() {
            return Err(crate::watchdog::WATCHDOG_UNAVAILABLE.into());
        }
        let deadline = write_deadline(engine.state(), id)?;
        let before = clock.now_ns()?;
        let completion_deadline = std::time::Instant::now()
            .checked_add(std::time::Duration::from_nanos(
                options
                    .maximum_admission_ns
                    .checked_add(timeout_ns)
                    .ok_or("asynchronous completion deadline overflow")?,
            ))
            .ok_or("asynchronous completion deadline overflow")?;
        if !write_fits(deadline, before, options.maximum_admission_ns, timeout_ns) {
            return Err(WRITE_NOT_COVERED.into());
        }
        // Fail before admission if authority cannot cover the complete request.
        let sample = clock.fencing_sample()?;
        let guard = options.authority.guard(
            options.owner,
            options.term,
            &sample,
            options.maximum_admission_ns,
        )?;
        if increasing {
            watchdog
                .as_ref()
                .ok_or(crate::watchdog::WATCHDOG_UNAVAILABLE)?
                .check(&guard.lease, &sample, options.maximum_admission_ns)?;
        }
        drop(guard);
        engine.take_command(id, before, options.accounting_time)?;
        // fsync can consume freshness, risk/mandate or deadman validity. The
        // canonical writer revalidates all admission checks only after that
        // durable barrier, before publishing a worker permit.
        let revalidated: Result<()> = (|| {
            let after = clock.now_ns()?;
            if after < before || after.saturating_sub(before) > options.maximum_admission_ns {
                return Err("durable admission exceeded its time bound".into());
            }
            engine.state().attempt_still_admissible(id, after)?;
            let refreshed_deadline = write_deadline(engine.state(), id)?;
            if after
                .checked_add(timeout_ns)
                .is_none_or(|t| t >= refreshed_deadline)
            {
                return Err(WRITE_NOT_COVERED.into());
            }
            Ok(())
        })();
        if let Err(reason) = revalidated {
            engine.apply(Event::Receipt(refusal(id, format!("not-sent:{reason}"))))?;
            return Err(WRITE_NOT_COVERED.into());
        }
        let client = client.clone();
        let credentials = Credentials::new(credentials.key.clone(), credentials.secret.clone())?;
        let mut worker_clock = clock.clone();
        let owner = options.owner.to_owned();
        let term = options.term;
        let maximum_admission_ns = options.maximum_admission_ns;
        let maximum_response_bytes = options.maximum_response_bytes;
        let timestamp_ms = options.timestamp_ms;
        let handoff = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(WRITE_PERMITTED));
        let worker_handoff = handoff.clone();
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let spawned = std::thread::Builder::new()
            .name("order-write".into())
            .spawn(move || {
                let result = (|| {
                    let after = worker_clock.now_ns()?;
                    if after < before
                        || after.saturating_sub(before) > maximum_admission_ns
                        || after.checked_add(timeout_ns).is_none_or(|t| t >= deadline)
                    {
                        return Err("asynchronous write permit expired".into());
                    }
                    let authority =
                        Authority::open(&authority_path, maximum_response_bytes.max(4096))?;
                    let sample = worker_clock.fencing_sample()?;
                    let guard = authority.guard(&owner, term, &sample, timeout_ns)?;
                    let protector_deadline = if increasing {
                        watchdog
                            .as_ref()
                            .ok_or(crate::watchdog::WATCHDOG_UNAVAILABLE)?
                            .check(&guard.lease, &sample, timeout_ns)?
                    } else {
                        u64::MAX
                    };
                    // Reading authority/readiness can itself stall. Refresh both
                    // clocks after that IO, then only the atomic socket handoff
                    // remains. The same authority guard is still held.
                    let final_now = worker_clock.now_ns()?;
                    let final_sample = worker_clock.fencing_sample()?;
                    if final_now < before
                        || final_now.saturating_sub(before) > maximum_admission_ns
                        || final_now
                            .checked_add(timeout_ns)
                            .is_none_or(|t| t >= deadline)
                        || final_sample.epoch != guard.lease.epoch
                        || final_sample.lower_ns < sample.lower_ns
                        || final_sample
                            .upper_ns
                            .checked_add(timeout_ns)
                            .is_none_or(|t| t >= guard.lease.valid_until_ns.min(protector_deadline))
                    {
                        return Err("asynchronous final write window expired".into());
                    }
                    // The successful state transition is the start of the
                    // socket attempt. Cancellation cannot win afterward.
                    send_if_permitted(&worker_handoff, || {
                        client.request(
                            &wire.method,
                            &wire.path,
                            &wire.parameters,
                            Some(&credentials),
                            timestamp_ms,
                        )
                    })
                })();
                let _ = sender.send(result);
            });
        if spawned.is_err() {
            // `spawn` returns an error only when the closure was not started,
            // so there is no socket attempt to reconcile. Persist that exact
            // local no-send fact before surfacing the infrastructure failure.
            engine.apply(Event::Receipt(refusal(
                id,
                "not-sent: order worker could not start".into(),
            )))?;
            return Err("order worker could not start; command durably recorded not-sent".into());
        }
        Ok(Self {
            id,
            binding: binding.clone(),
            accounting_time: options.accounting_time,
            maximum_response_bytes,
            handoff,
            receiver,
            finished: false,
            timeout_ns,
            completion_deadline,
        })
    }

    /// The write has not been handed to its socket and has not been
    /// revoked: a check may still stop it.
    pub fn unsent(&self) -> bool {
        !self.finished && self.handoff.load(std::sync::atomic::Ordering::Acquire) == WRITE_PERMITTED
    }
    /// Whether the write, still unsent, may go on `state` at `now_ns`: the
    /// checks of its admission (`State::attempt_still_admissible`) and a
    /// request that completes before its intent and health deadlines.
    pub fn recheck(&self, state: &mm_core::engine::State, now_ns: u64) -> Result<()> {
        state.attempt_still_admissible(self.id, now_ns)?;
        let deadline = write_deadline(state, self.id)?;
        if now_ns
            .checked_add(self.timeout_ns)
            .is_none_or(|t| t >= deadline)
        {
            return Err(WRITE_NOT_COVERED.into());
        }
        Ok(())
    }
    pub fn cancel_unsent(&self) -> bool {
        self.handoff
            .compare_exchange(
                WRITE_PERMITTED,
                WRITE_REVOKED,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_ok()
    }
    pub fn is_finished(&self) -> bool {
        self.finished
    }
    pub fn poll(&mut self, engine: &mut Engine) -> Result<Option<handoff::Outcome>> {
        if self.finished {
            return Ok(None);
        }
        let result = match self.receiver.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                if std::time::Instant::now() < self.completion_deadline {
                    return Ok(None);
                }
                // A lost/stalled worker must not suspend protection forever.
                // Keep this slot and its request reservation: the thread may
                // still own the sending lock or have reached the exchange.
                // The caller enters its existing failed-driver/Unclean path;
                // only independent takeover/reconciliation can resolve it.
                self.cancel_unsent();
                if awaiting_response(engine, self.id) {
                    engine.apply(Event::Timeout {
                        command_id: self.id,
                    })?;
                }
                return Err("order worker exceeded its bounded completion deadline".into());
            }
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("order worker result lost".into())
            }
        };
        self.finished = true;
        let mut response = None;
        let uncertainty = match result {
            Ok(raw) => {
                let payload = serde_json::to_vec(&raw).map_err(|e| e.to_string())?;
                if payload.len() <= self.maximum_response_bytes {
                    let evidence_hash = hash(&payload);
                    // The unique Core WAL retains the exact response before
                    // counters or a command receipt derive facts from it.
                    engine.apply(Event::TransportResponse {
                        command_id: self.id,
                        payload: payload.clone(),
                    })?;
                    record_usage(engine, &raw, self.accounting_time)?;
                    let uncertainty = if std::time::Instant::now() >= self.completion_deadline {
                        Some("order response arrived outside bounded completion window".into())
                    } else if !raw.complete {
                        Some("incomplete order response requires reconciliation".into())
                    } else if awaiting_response(engine, self.id) {
                        settle(engine, &self.binding, self.id, &raw, &evidence_hash)
                    } else {
                        Some("order write requires private/query reconciliation".into())
                    };
                    response = Some(handoff::Response {
                        evidence_hash,
                        payload,
                    });
                    uncertainty
                } else {
                    Some("order response outside bounded evidence contract".into())
                }
            }
            // The worker stopped before the socket handoff: nothing was sent,
            // so nothing can exist at the exchange.
            Err(reason)
                if self.handoff.load(std::sync::atomic::Ordering::Acquire) != WRITE_STARTED
                    && engine.state().commands.get(&self.id).is_some_and(|intent| {
                        matches!(
                            intent.status,
                            CommandStatus::Attempted | CommandStatus::Unknown
                        )
                    }) =>
            {
                engine
                    .apply(Event::Receipt(refusal(
                        self.id,
                        format!("not-sent:{reason}"),
                    )))
                    .err()
                    .map(|e| format!("{reason}; {e}"))
            }
            Err(reason) => Some(reason),
        };
        if uncertainty.is_some()
            && engine.state().commands.get(&self.id).is_some_and(|i| {
                matches!(
                    i.status,
                    mm_core::engine::CommandStatus::Attempted
                        | mm_core::engine::CommandStatus::Unknown
                )
            })
        {
            engine.apply(Event::Timeout {
                command_id: self.id,
            })?;
        }
        Ok(Some(handoff::Outcome {
            command_id: self.id,
            sent: self.handoff.load(std::sync::atomic::Ordering::Acquire) == WRITE_STARTED,
            response,
            uncertainty,
        }))
    }
}
impl Drop for AsyncDispatch {
    fn drop(&mut self) {
        self.cancel_unsent();
    }
}

#[cfg(feature = "live-orders")]
fn send_if_permitted<T>(
    handoff: &std::sync::atomic::AtomicU8,
    send: impl FnOnce() -> Result<T>,
) -> Result<T> {
    use std::sync::atomic::Ordering;
    if handoff
        .compare_exchange(
            WRITE_PERMITTED,
            WRITE_STARTED,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .is_err()
    {
        return Err("asynchronous write permit revoked before send".into());
    }
    send()
}

#[cfg(test)]
mod asynchronous_write_tests {
    use super::*;
    use std::sync::atomic::{AtomicU8, Ordering};
    #[test]
    fn stalled_worker_retains_its_slot_and_revokes_an_unsent_permit() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let binding = serde_json::from_value(fixture["binding"].clone()).unwrap();
        let config = serde_json::from_value(fixture["core"].clone()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::create(&dir.path().join("wal"), config, 1 << 20).unwrap();
        let (_sender, receiver) = std::sync::mpsc::sync_channel(1);
        let mut pending = AsyncDispatch {
            id: 0,
            binding,
            accounting_time: TimeRange {
                lower_ms: 0,
                upper_ms: 1,
            },
            maximum_response_bytes: 4096,
            handoff: std::sync::Arc::new(AtomicU8::new(WRITE_PERMITTED)),
            receiver,
            finished: false,
            timeout_ns: 1,
            completion_deadline: std::time::Instant::now(),
        };
        let sequence = engine.state().sequence;
        assert!(
            pending
                .poll(&mut engine)
                .unwrap_err()
                .contains("completion deadline")
        );
        assert!(!pending.is_finished());
        assert_eq!(pending.handoff.load(Ordering::Acquire), WRITE_REVOKED);
        assert_eq!(engine.state().sequence, sequence);
    }

    #[test]
    fn revoked_or_consumed_permit_never_calls_socket_sender() {
        let handoff = AtomicU8::new(WRITE_REVOKED);
        assert!(
            send_if_permitted::<()>(&handoff, || panic!("revoked write reached socket")).is_err()
        );
        assert_eq!(handoff.load(Ordering::Acquire), WRITE_REVOKED);
        handoff.store(WRITE_PERMITTED, Ordering::Release);
        let response = send_if_permitted(&handoff, || Ok("one write")).unwrap();
        assert_eq!(response, "one write");
        assert_eq!(handoff.load(Ordering::Acquire), WRITE_STARTED);
        assert!(send_if_permitted::<()>(&handoff, || panic!("write repeated")).is_err());
    }
}

#[cfg(test)]
#[path = "execution_outcome_tests.rs"]
pub(crate) mod outcome_tests;
