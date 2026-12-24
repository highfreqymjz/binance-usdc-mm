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
    joint::{
        control::Action,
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
        let settlement = self.contract.identity.settlement_currency.as_str();
        if !matches!(settlement, "USDT" | "USDC")
            || symbol.strip_suffix(settlement).is_none_or(str::is_empty) {
            return Err("unsupported linear perpetual product".into());
        }
        Ok(())
    }
    pub fn check_state(&self, state: &State) -> Result<()> {
        self.validate()?;
        if self.contract != state.config.contract {
            return Err("adapter/core contract mismatch".into());
        }
        if let Some(persisted) = &state.adapter_binding
            && self.adapter_fingerprint()? != *persisted
        {
            return Err("adapter/core deployment binding mismatch".into());
        }
        Ok(())
    }
    pub(crate) fn check_bound_state(&self, state: &State) -> Result<()> {
        self.check_state(state)?;
        if state.adapter_binding.is_none() {
            return Err("recovery source lacks a deployment binding".into());
        }
        Ok(())
    }
    pub(crate) fn adapter_fingerprint(&self) -> Result<String> {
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
        let digest = crate::json_digest(&(
            self.venue,
            self.environment,
            &self.contract.identity.account,
            &self.contract.identity.instrument,
            &self.deployment,
        ))?;
        let namespace = crate::digest_prefix(&digest);
        Ok(format!("mm{namespace:016x}{order_id:016x}"))
    }
    pub fn bind_engine(&self, engine: &mut Engine) -> Result<()> {
        self.check_state(engine.state())?;
        if engine.state().adapter_binding.is_none() {
            let fingerprint = self.adapter_fingerprint()?;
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
/// Where a durable command goes (final design "Binance 连接"): an
/// ordinary command (a post, an amendment, a cancel the economic decision
/// made) is a ws-fapi request on the one command connection, never REST
/// and never both; a protective one (a reduce-only disposal, a cancel the
/// protection or the outage path made) stays on its own REST path, so a
/// failure of the trading WebSocket never takes protection with it.
#[derive(Debug, Clone)]
pub enum Wire {
    Ws { params: OrderParams },
    Rest(WireRequest),
}

/// One immutable set of fields feeds both signing and JSON. Only the
/// protective REST path materializes a string map.
#[derive(Debug, Clone)]
pub struct OrderParams {
    symbol: String,
    action: OrderAction,
}

#[derive(Debug, Clone)]
enum OrderAction {
    Place { id: String, side: &'static str, price: String, qty: String, reduce_only: bool },
    Modify { id: String, side: &'static str, price: String, qty: String, modify_id: String },
    Cancel { id: String },
}

impl OrderParams {
    fn method(&self) -> crate::network::command::WsMethod {
        use crate::network::command::WsMethod;
        match &self.action {
            OrderAction::Place { .. } => WsMethod::Place,
            OrderAction::Modify { .. } => WsMethod::Modify,
            OrderAction::Cancel { .. } => WsMethod::Cancel,
        }
    }
}

impl crate::network::command::CommandFields for &OrderParams {
    fn fields(&self) -> impl Iterator<Item = (&str, &str)> + Clone {
        let symbol = Some(("symbol", self.symbol.as_str()));
        // Binance signs ASCII key order. No transport fields belong here.
        let fields: [Option<(&str, &str)>; 9] = match &self.action {
            OrderAction::Place { id, side, price, qty, reduce_only } => [
                Some(("newClientOrderId", id)), Some(("newOrderRespType", "ACK")),
                Some(("price", price)), Some(("quantity", qty)),
                reduce_only.then_some(("reduceOnly", "true")), Some(("side", side)),
                symbol, Some(("timeInForce", "GTX")), Some(("type", "LIMIT")),
            ],
            OrderAction::Modify { id, side, price, qty, modify_id } => [
                Some(("modifyId", modify_id)), Some(("origClientOrderId", id)),
                Some(("price", price)), Some(("quantity", qty)), Some(("side", side)),
                symbol, None, None, None,
            ],
            OrderAction::Cancel { id } => [
                Some(("origClientOrderId", id)), symbol, None, None, None, None, None, None, None,
            ],
        };
        fields.into_iter().flatten()
    }
}

fn wire_side(side: i8) -> Result<&'static str> {
    match side {
        1 => Ok("BUY"),
        -1 => Ok("SELL"),
        _ => Err("invalid wire side".into()),
    }
}

/// Encode only the durable intent borrowed from the bound engine.
fn prepare(binding: &Binding, state: &State, intent: &mm_core::engine::Intent) -> Result<Wire> {
    let command = &intent.command;
    let ordinary = intent.is_ordinary();
    if matches!(command.action, Action::Post { .. } | Action::Amend { .. }) {
        if crate::session::quote_read_only() {
            return Err("maker write inhibited by MM_QUOTE_READ_ONLY".into());
        }
        if !ordinary || intent.prepared_working_cut.is_none() {
            return Err("maker write lacks certified economic preparation".into());
        }
    }
    let u = binding.contract.units();
    let caps = &binding.contract.capabilities;
    let symbol = &binding.contract.identity.instrument;
    let qty = |q: i64| q.checked_mul(u.lot).ok_or("wire quantity overflow");
    let price = |v: i64| v.checked_mul(u.tick).ok_or("wire price overflow");
    let rest = |method: &str, parameters| Wire::Rest(WireRequest {
        method: method.into(), path: "/fapi/v1/order".into(), parameters,
    });
    let action = match &command.action {
        Action::Cancel { key } => {
            if !caps.cancel { return Err("cancel capability missing".into()); }
            let id = binding.client_id(key.id)?;
            if !ordinary {
                return Ok(rest("DELETE", BTreeMap::from([
                    ("origClientOrderId".into(), id), ("symbol".into(), symbol.clone()),
                ])));
            }
            OrderAction::Cancel { id }
        }
        Action::Post { key, side, price: limit, lots } => {
            if !caps.post_only { return Err("post-only capability missing".into()); }
            let price_atoms = price(*limit)?;
            let quantity_atoms = qty(*lots)?;
            OrderAction::Place {
                id: binding.client_id(key.id)?,
                side: wire_side(*side)?,
                reduce_only: binding.contract.maker_reduce_only(price_atoms, quantity_atoms)?,
                price: wire_decimal(price_atoms, u.price_decimals)?,
                qty: wire_decimal(quantity_atoms, u.quantity_decimals)?,
            }
        }
        Action::Amend { key, price: limit, total_lots, .. } => {
            if !caps.amend_loses_priority { return Err("amend capability missing".into()); }
            let order = state.orders.get(&key.id).ok_or("missing amend order")?;
            OrderAction::Modify {
                id: binding.client_id(key.id)?,
                modify_id: i64::try_from(command.id).map_err(|_| "modifyId exceeds venue integer range")?.to_string(),
                side: wire_side(i8::try_from(order.order.side).map_err(|_| "invalid side")?)?,
                price: wire_decimal(price(*limit)?, u.price_decimals)?,
                qty: wire_decimal(qty(*total_lots)?, u.quantity_decimals)?,
            }
        }
        Action::Reduce { side, lots, limit } => {
            if (limit.is_some() && !caps.reduce_only_limit)
                || (limit.is_none() && !caps.reduce_only_market)
            {
                return Err("reduce capability missing".into());
            }
            let mut fields = BTreeMap::from([
                ("newClientOrderId".into(), binding.client_id(command.id)?),
                ("reduceOnly".into(), "true".into()),
                ("side".into(), wire_side(*side)?.into()),
                ("symbol".into(), symbol.clone()),
                ("quantity".into(), wire_decimal(qty(*lots)?, u.quantity_decimals)?),
                ("type".into(), if limit.is_some() { "LIMIT" } else { "MARKET" }.into()),
            ]);
            if let Some(limit) = limit {
                fields.insert("timeInForce".into(), "IOC".into());
                fields.insert("price".into(), wire_decimal(price(*limit)?, u.price_decimals)?);
            }
            return Ok(rest("POST", fields));
        }
    };
    Ok(Wire::Ws { params: OrderParams { symbol: symbol.clone(), action } })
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
/// Late or unusable evidence can impose restrictions. It cannot settle
/// a throttle, attest account health or offset a reserved request.
pub(crate) fn record_restrictions(engine: &mut Engine, response: &Response) -> Result<()> {
    let (_, throttle, restriction) = response.usage();
    if throttle.is_none() && restriction.is_none() { return Ok(()); }
    let upper_server_ms = crate::rest::system_wall_ms()?
        .saturating_add(crate::clock_check::uncertainty_ms(engine.state()));
    apply_restrictions(engine, throttle, restriction, upper_server_ms)
}

pub(crate) fn restrict_account(engine: &mut Engine) -> Result<()> {
    if !engine.state().halted.contains(crate::outcome::ACCOUNT_RESTRICTED_HALT) {
        engine.apply(Event::Trip { reason: crate::outcome::ACCOUNT_RESTRICTED_HALT.into() })?;
        engine.commit_pending()?;
    }
    Ok(())
}

fn apply_restrictions(engine: &mut Engine, throttle: Option<crate::rest::Throttle>,
    restriction: Option<i64>, upper_server_ms: u64) -> Result<()> {
    if restriction.is_some() {
        restrict_account(engine)?;
    }
    if let Some(throttle) = throttle {
        engine.apply(Event::RequestThrottled {
            upper_server_ms,
            retry_after_ms: throttle.retry_after_ms,
            ban: throttle.ban,
        })?;
        engine.commit_pending()?;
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
    request: Option<String>,
) -> Result<()> {
    apply_usage(engine, response, time, request, response.usage())
}

fn apply_usage(
    engine: &mut Engine, response: &Response, time: TimeRange, request: Option<String>,
    (accepted, throttle, restriction): (bool, Option<crate::rest::Throttle>, Option<i64>),
) -> Result<()> {
    apply_restrictions(engine, throttle, restriction, time.upper_ms)?;
    if !time.upper_ms.checked_sub(time.lower_ms)
        .is_some_and(|span| span <= mm_core::request_budget::MAXIMUM_ACCOUNTING_RANGE_MS)
    {
        return Ok(());
    }
    if accepted {
        settle_throttle(engine, time.lower_ms)?;
    }
    let limits = &engine.state().requests.budget.limits;
    let used: BTreeMap<String, u64> = response
        .counters
        .iter()
        .filter(|(name, _)| {
            limits.get(*name).is_some_and(|limit| {
                crate::rest::counter_window_ms(name) == Some(limit.window_ms)
            })
        })
        .map(|(name, used)| (name.clone(), *used))
        .collect();
    if !used.is_empty() {
        engine.apply(Event::RequestObserved { time, used, request })?;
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
fn settle(
    engine: &mut Engine,
    binding: &Binding,
    id: u64,
    status: u16,
    body: Option<&serde_json::Value>,
    evidence_hash: &str,
    receive_ns: u64,
) -> Result<Option<String>> {
    // An ambiguous answer leaves the attempt unresolved. A Core commit
    // failure must reach the driver, not be relabelled as a timeout.
    let receipt = match receipt_of(binding, engine.state(), id, status, body, evidence_hash) {
        Ok(receipt) => receipt,
        Err(reason) => return Ok(Some(reason)),
    };
    engine.apply(Event::ReceiptObserved { receipt, receive_ns })?;
    Ok(None)
}
/// The receipt a response proves for command `id` (pure): a stated refusal,
/// or an acceptance with the order it reports; Err when neither is proven
/// (an immediate reduce's acknowledgement awaits its executions).
fn receipt_of(
    binding: &Binding, state: &State, id: u64, status: u16, body: Option<&serde_json::Value>, evidence_hash: &str,
) -> Result<Receipt> {
    use crate::outcome::{Operation, Verdict, classify};
    let action = &state.commands.get(&id).ok_or("unknown command")?.command.action;
    match classify(binding, Operation::of(action, id), status, body, evidence_hash) {
        Verdict::NotExecuted(rule) => Ok(refusal(id, evidence_hash.into(), Some(rule))),
        // An immediate order is only complete with its executions and final
        // state; the acknowledgement alone would leave it looking live.
        Verdict::Accepted(_) if matches!(action, Action::Reduce { .. }) => {
            Err("reduce acknowledgement awaits execution evidence".into())
        }
        Verdict::Accepted(order) => crate::reconcile::write_receipt(binding, state, id, &order),
        Verdict::Unknown(reason) => Err(reason),
    }
}
pub(crate) fn refusal(command_id: u64, evidence: String, rejection_rule: Option<String>) -> Receipt {
    Receipt {
        command_id,
        outcome: ReceiptOutcome::Rejected,
        rejection_rule,
        total: 0,
        filled: 0,
        terminal: false,
        effective_ms: None,
        placed_ms: None,
        evidence,
    }
}

/// The command cannot be handed off under its current authority.
pub(crate) const WRITE_NOT_COVERED: &str = "intent cannot cover asynchronous bounded write";

/// Exclusive socket handoff deadline for command `id`:
/// its intent's expiry and, for a post or amend, every account health
/// deadline.
fn write_deadline(state: &mm_core::engine::State, id: u64, rest_reserve_ns: u64) -> Result<u64> {
    let intent = state.commands.get(&id).ok_or("missing durable command")?;
    let mut deadline = intent.expires_ns;
    if matches!(
        intent.command.action,
        Action::Post { .. } | Action::Amend { .. }
    ) {
        let h = state.account_basis().ok_or("account health missing")?;
        deadline = [
            deadline,
            state.feedback_review_deadline_ns(id).map_err(|_| WRITE_NOT_COVERED)?,
            h.valid_until_ns,
            h.public_valid_until_ns,
            h.private_valid_until_ns,
            h.transport_valid_until_ns,
        ]
        .into_iter()
        .min()
        .ok_or("no write deadline")?;
    }
    Ok(deadline.saturating_sub(rest_reserve_ns))
}

/// At most one bounded order write, with no Engine or WAL in the I/O worker.
/// Dropping/cancelling this handle never releases the admitted risk; only
/// `poll` does, on a stated refusal or when the worker never reached the socket.
const WRITE_PERMITTED: u8 = 0;
const WRITE_REVOKED: u8 = 1;
const WRITE_STARTED: u8 = 2;
const WRITE_PAUSED: u8 = 3;

/// Service-clock boundaries in the successful scheduler turn only.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub(crate) struct AdmissionTrace {
    pub driver_ns: u64,
    pub reserve_start_ns: u64,
    pub reserve_published: bool,
    pub protected_ns: u64,
    pub lease_done_ns: u64,
    pub clock_done_ns: u64,
    pub clock_publications: u64,
    pub windows_start_ns: u64,
    pub windows_published: bool,
    pub ready_ns: u64,
    pub checked_ns: u64,
    pub selected_ns: u64,
    pub submit_ns: u64,
    pub prior_publications: u64,
}

/// Local times of one order write, for the operating latency windows
/// (#408): the Attempt event, the wait for its durable watermark, the socket
/// handoff and the receipt of the response. `attempt_ns`, `send_ns` and
/// `response_ns` are readings of the service clock; a response time is the
/// local receipt of the venue's answer, not the time the order took effect.
#[derive(Debug, Clone, Copy)]
pub struct SendTrace {
    pub command_id: u64,
    pub(crate) admission: Option<AdmissionTrace>,
    pub decision_ingress_ns: Option<u64>,
    pub attempt_ns: u64,
    /// Local admission sample before encoding on WS. REST uses the same
    /// final-window sample as the handoff to its request worker.
    pub permit_sample_ns: Option<u64>,
    /// Attempt → durable watermark, for a write that waits for it.
    pub durable_wait_ns: Option<u64>,
    /// Journal publication only, excludes admission, projection and encoding.
    pub publish_ns: Option<u64>,
    /// The socket handoff; None when nothing was sent.
    pub send_ns: Option<u64>,
    /// The response read; None without a response.
    pub response_ns: Option<u64>,
    /// The write went over the ordinary command connection (ws-fapi), not
    /// REST: its send-to-answer time is the WebSocket round trip.
    pub ws: bool,
}

/// Holds back the order write its driver has released, if it has not yet
/// been handed to its socket: called before a hard fact is applied
/// (`Engine::set_before_fact`), so the write is checked against that fact
/// before it leaves (`Driver::revalidate_pending`) and resumed or revoked.
/// Observations (public market data, derived health) never call it: a
/// released write is not interrupted for them, only checked at the end of
/// the turn that applied them.
#[derive(Clone, Default)]
pub(crate) struct Hold(std::sync::Arc<std::sync::Mutex<Option<HoldHandle>>>);
type HoldHandle = (std::sync::Arc<std::sync::atomic::AtomicU8>, std::sync::Arc<std::sync::Mutex<u64>>);
impl Hold {
    /// `task` is the write a later `hold` holds back.
    pub(crate) fn bind(&self, task: &AsyncDispatch) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some((task.handoff.clone(), task.deadline.clone()));
    }
    pub(crate) fn hold(&self) {
        use std::sync::atomic::Ordering;
        if let Some((handoff, gate)) = &*self.0.lock().unwrap_or_else(|e| e.into_inner()) {
            // Serialized with the worker's final check and handoff, which
            // hold the same gate: the write has either started or waits.
            let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
            let _ = handoff.compare_exchange(WRITE_PERMITTED, WRITE_PAUSED, Ordering::AcqRel, Ordering::Acquire);
        }
    }
}

/// What carries a write to the venue once its permit is given.
enum Writer {
    /// A protective REST write: its blocking HTTP request runs on a worker
    /// thread of its own (off the service thread), which waits for the
    /// permit, takes the final checks and sends.
    Thread {
        worker: std::thread::Thread,
        receiver: std::sync::mpsc::Receiver<Result<(Response, Option<u64>)>>,
    },
    /// An ordinary ws-fapi write: handed to the long-lived command
    /// connection (`network::command::CommandIo`) from the service thread
    /// when the permit is given, under the same final checks (the authority
    /// guard and the watchdog readiness never wait), and its answer taken
    /// without waiting. Core → command thread → venue.
    Ws(std::sync::Mutex<WsWriter>),
}

/// The state of an ordinary ws-fapi write (`Writer::Ws`).
struct WsWriter {
    commands: std::sync::Arc<crate::network::command::CommandIo>,
    authority: Authority,
    owner: String,
    term: u64,
    watchdog: Option<crate::watchdog::Readiness>,
    increasing: bool,
    clock: crate::driver::Clock,
    before: u64,
    maximum_admission_ns: u64,
    timeout_ns: u64,
    completion_deadline_ns: u64,
    command_id: u64,
    attempt: Option<u64>,
    params: OrderParams,
    /// The request handed to the connection, awaiting its answer.
    sent: Option<crate::network::command::Handoff>,
    sibling: Option<(u64, crate::network::command::Handoff)>,
    /// The write's outcome, once it has one: why it was never handed to the
    /// connection (its answer is taken from the connection, `take`).
    result: Option<Result<(Response, Option<u64>)>>,
}

/// The final window of a write about to be handed to its socket, under the
/// authority guard taken at `sample` and the gate's live deadline `limit`:
/// still inside its admission and timeout, the lease epoch unchanged, the
/// clock not run backwards, and the request completing before the lease
/// (and, for an increasing write, the watchdog's protection deadline) ends.
#[allow(clippy::too_many_arguments)]
fn final_window(
    before: u64, maximum_admission_ns: u64, timeout_ns: u64, limit: u64, final_now: u64,
    sample: &mm_core::fencing::ClockSample, final_sample: &mm_core::fencing::ClockSample,
    lease: &mm_core::fencing::Lease, protector_deadline: u64,
) -> bool {
    !(final_now < before
        || final_now.saturating_sub(before) > maximum_admission_ns
        || final_now >= limit
        || final_sample.epoch != lease.epoch
        || final_sample.lower_ns < sample.lower_ns
        || final_sample.upper_ns.checked_add(timeout_ns).is_none_or(|t| t >= lease.valid_until_ns.min(protector_deadline)))
}

impl WsWriter {
    /// Hand the write to the command connection if its permit is given now:
    /// the admission window, the authority guard and (for an increasing
    /// write) the watchdog readiness, then the gate's final check and the
    /// atomic PERMITTED → STARTED transition, after which nothing can
    /// cancel it. A paused write is left for a later call; a revoked or
    /// expired one gets its not-sent result. The guard is held through the
    /// handoff to the connection, as on the REST path.
    fn send_permitted(
        &mut self, handoff: &std::sync::atomic::AtomicU8, gate: &std::sync::Mutex<u64>,
        permit_sample_ns: &std::sync::atomic::AtomicU64,
        sent_ns: &std::sync::atomic::AtomicU64, not_sent: &std::sync::atomic::AtomicBool,
    ) {
        use std::sync::atomic::Ordering;
        if self.sent.is_some() || self.result.is_some() {
            return;
        }
        let outcome: Result<()> = (|| {
            match handoff.load(Ordering::Acquire) {
                WRITE_PAUSED => return Ok(()),
                WRITE_PERMITTED => (),
                _ => return Err("asynchronous write revoked".into()),
            }
            let after = self.clock.now_ns()?;
            let deadline = *gate.lock().map_err(|_| "dispatch gate poisoned")?;
            if after < self.before
                || after.saturating_sub(self.before) > self.maximum_admission_ns
                || after >= deadline
            {
                return Err("asynchronous write permit expired".into());
            }
            let sample = self.clock.fencing_sample()?;
            let guard = self.authority.guard(&self.owner, self.term, &sample, self.timeout_ns)?;
            let protector_deadline = if self.increasing {
                self.watchdog.as_ref().ok_or(crate::watchdog::WATCHDOG_UNAVAILABLE)?.check(&guard.lease, &sample, self.timeout_ns)?
            } else {
                u64::MAX
            };
            // Serialized with a hold (`Hold::hold`) and a recheck on the gate.
            let limit = gate.lock().map_err(|_| "dispatch gate poisoned")?;
            let final_now = self.clock.now_ns()?;
            let final_sample = self.clock.fencing_sample()?;
            if !final_window(self.before, self.maximum_admission_ns, self.timeout_ns, *limit, final_now, &sample, &final_sample, &guard.lease, protector_deadline) {
                return Err("asynchronous final write window expired".into());
            }
            let limit_deadline = *limit;
            match handoff.compare_exchange(WRITE_PERMITTED, WRITE_STARTED, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => {
                    drop(limit);
                    permit_sample_ns.store(final_now, Ordering::Release);
                    let write = crate::network::command::CommandWrite {
                        command_id: self.command_id,
                        attempt: self.attempt.ok_or("ws-fapi write without its Attempt")?,
                        method: self.params.method(),
                        // A ready sibling pauses this write. Borrow through the handoff
                        // so the same unsigned parameters survive the next validation.
                        params: &self.params,
                        // The closure checks quote expiry immediately before send.
                        deadline_ns: self.completion_deadline_ns,
                    };
                    let sent = self.commands.send_validated(write, self.sibling.as_ref(), || {
                        let handoff_sample = self.clock.fencing_sample()?;
                        let handoff_now = self.clock.now_ns()?;
                        if !final_window(
                            self.before, self.maximum_admission_ns, self.timeout_ns, limit_deadline,
                            handoff_now, &final_sample, &handoff_sample, &guard.lease, protector_deadline,
                        ) {
                            return Err("asynchronous socket handoff window expired".into());
                        }
                        Ok(handoff_now)
                    });
                    guard.finish();
                    match sent {
                        Ok(request) => {
                            // The command channel stamps the actual frame
                            // handoff, after signing and encoding. Persist
                            // that timestamp rather than the earlier permit
                            // check time.
                            sent_ns.store(request.sent_ns, Ordering::Release);
                            self.sent = Some(request);
                            Ok(())
                        }
                        Err(crate::network::command::NotSent::PeerReady) => {
                            handoff.store(WRITE_PAUSED,Ordering::Release);
                            Ok(())
                        }
                        Err(refused) => {
                            not_sent.store(true, Ordering::Release);
                            Err(format!("ws-fapi write not sent: {refused:?}"))
                        }
                    }
                }
                Err(WRITE_PAUSED) => Ok(()),
                Err(_) => Err("asynchronous write revoked".into()),
            }
        })();
        if let Err(reason) = outcome {
            self.result = Some(Err(reason));
        }
    }

    /// The write's outcome if it has one now (never waiting): its not-sent
    /// result, or the connection's answer to its request; at the completion
    /// deadline an unanswered request is unknown (a later answer goes to the
    /// session queue) and an unsent write is revoked.
    fn take(&mut self, handoff: &std::sync::atomic::AtomicU8, completion_deadline: std::time::Instant) -> Option<Result<(Response, Option<u64>)>> {
        use std::sync::atomic::Ordering;
        if let Some(result) = self.result.take() {
            return Some(result);
        }
        let due = std::time::Instant::now() >= completion_deadline;
        match &self.sent {
            Some(request) => match self.commands.take(request, due) {
                Some(event) => Some(crate::command_link::timed_response(Some(event))
                    .map(|(response, received)| (response, Some(received)))),
                None if due => {
                    Some(crate::command_link::response_of(None).map(|response| (response, None)))
                }
                None => None,
            },
            None if due => {
                let _ = handoff.try_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                    matches!(state, WRITE_PAUSED | WRITE_PERMITTED).then_some(WRITE_REVOKED)
                });
                Some(Err("asynchronous write permit expired".into()))
            }
            None => None,
        }
    }
}

pub struct AsyncDispatch {
    id: u64,
    pub(crate) admission: Option<AdmissionTrace>,
    decision_ingress_ns: Option<u64>,
    binding: Binding,
    accounting_time: TimeRange,
    maximum_response_bytes: usize,
    handoff: std::sync::Arc<std::sync::atomic::AtomicU8>,
    writer: Writer,
    permit_sample_ns: std::sync::atomic::AtomicU64,
    /// The writer's clock when it handed the write to its socket; zero
    /// until then. Committed to the Core once (`record_sent`) and read by
    /// the latency trace (`trace`).
    sent_ns: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// The ws-fapi transport refused the write (`NotSent`): nothing was sent.
    not_sent: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// The write goes over the ordinary command connection (`Wire::Ws`).
    ws: bool,
    sent_recorded: bool,
    deadline: std::sync::Arc<std::sync::Mutex<u64>>,
    finished: bool,
    rest_reserve_ns: u64,
    completion_deadline: std::time::Instant,
    completion_deadline_ns: u64,
    cancel: bool,
    attempt_ns: u64,
    durable_wait_ns: Option<u64>,
    publish_ns: Option<u64>,
    response_ns: Option<u64>,
}
pub(crate) enum Admission {
    Withdraw(u64),
    Staged(AsyncDispatch, Option<AsyncDispatch>),
}

impl AsyncDispatch {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn start(
        engine: &mut Engine,
        binding: &Binding,
        id: u64,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &crate::driver::Clock,
        authority_path: std::path::PathBuf,
        watchdog: Option<crate::watchdog::Readiness>,
        paused: bool,
        waker: Option<crate::wake::Waker>,
        commands: Option<&std::sync::Arc<crate::network::command::CommandIo>>,
        sibling: Option<(u64, crate::network::command::Handoff)>,
        peer: Option<u64>,
    ) -> Result<Admission> {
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
        let intent = engine.state().commands.get(&id).ok_or("missing durable command")?;
        if intent.command.id != id {
            return Err("durable command identity mismatch".into());
        }
        let command = &intent.command;
        let wire = prepare(binding, engine.state(), intent)?;
        // An ordinary command has one path, the command connection: without
        // one it is not admitted at all (nothing staged, nothing sent).
        let commands = match &wire {
            Wire::Ws { .. } => Some(std::sync::Arc::clone(
                commands.ok_or("ordinary command connection unavailable: no ws-fapi command channel")?,
            )),
            Wire::Rest(_) => None,
        };
        let ws = commands.is_some();
        let increasing = matches!(command.action, Action::Post { .. } | Action::Amend { .. });
        let cancel = matches!(command.action, Action::Cancel { .. });
        // Only protective REST runs a blocking request on a separate worker.
        let rest_reserve_ns = if ws { 0 } else { timeout_ns };
        let deadline = write_deadline(engine.state(), id, rest_reserve_ns)?;
        // Encode both immutable wires before sampling one accounting window.
        // Only ordinary commands on the same WS route can share a commit.
        let paired = if let Some(next) = peer {
            let intent = engine.state().commands.get(&next).ok_or("missing prepared peer")?;
            let payload = prepare(binding, engine.state(), intent)?;
            if !ws || !matches!(payload, Wire::Ws { .. }) {
                return Err("paired handoff requires ordinary ws-fapi".into());
            }
            match write_deadline(engine.state(), next, 0) {
                Ok(expiry) => Some((next, payload, expiry)),
                Err(reason) if reason == WRITE_NOT_COVERED => None,
                Err(reason) => return Err(reason),
            }
        } else { None };
        let before = clock.now_ns()?;
        let mut paired = paired.filter(|(next, _, expiry)| before < *expiry
            && (!cancel || engine.state().safety_sendable(*next, before)));
        let attempted = clock.origin.checked_add(std::time::Duration::from_nanos(
            before.checked_sub(clock.base_ns).ok_or("attempt predates service clock")?,
        )).ok_or("asynchronous attempt time overflow")?;
        // Encoding and scheduling consume this leg's original request
        // window. Starting the durable Attempt cannot reset that clock.
        let setup_ms = crate::rest::system_wall_ms()?.checked_sub(options.timestamp_ms)
            .ok_or(WRITE_NOT_COVERED)?;
        let remaining = options.maximum_admission_ns
            .saturating_sub(setup_ms.saturating_mul(1_000_000));
        let available = deadline.saturating_sub(before);
        if remaining == 0 || available == 0 || (!ws && available <= remaining) {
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
        // The Attempt's WAL sequence: the identity its ws-fapi write carries.
        if cancel && !engine.state().safety_sendable(id, before) {
            return Err(WRITE_NOT_COVERED.into());
        }
        let (durable_attempt, publish_ns) = if increasing || cancel {
            use mm_core::engine::AttemptAdmission;
            match engine.stage_command_attempt(id, paired.as_ref().map(|x| x.0), before, options.accounting_time)? {
                AttemptAdmission::Withdraw(invalid) => return Ok(Admission::Withdraw(invalid)),
                AttemptAdmission::Durable { sequence, paired: admitted, publish_ns } => {
                    if !admitted { paired = None; }
                    (Some(sequence), publish_ns)
                }
            }
        } else {
            engine.take_command(id, before, options.accounting_time)?;
            (None, None)
        };
        // stage_command_attempt returns only after synchronous publication.
        // Both independent request serials share this observed watermark.
        // The final transport gate stays paused through risk revalidation.
        let durable_wait_ns = durable_attempt.map(|_|
            u64::try_from(attempted.elapsed().as_nanos()).unwrap_or(u64::MAX));
        // The reactor rechecks each paused WS writer against the latest
        // cut immediately before release. REST can start on admission.
        let deadline = if ws { deadline } else {
            let checked = (|| -> Result<u64> {
                let after = clock.now_ns()?;
                if after < before || after - before > remaining.min(available) {
                    return Err("durable admission exceeded its time bound".into());
                }
                engine.state().attempt_still_admissible(id, after)?;
                let limit = deadline.min(write_deadline(engine.state(), id, rest_reserve_ns)?);
                if after >= limit { return Err(WRITE_NOT_COVERED.into()); }
                Ok(limit)
            })();
            match checked {
                Ok(limit) => limit,
                Err(reason) => {
                    engine.apply(Event::Receipt(refusal(id, format!("not-sent:{reason}"), None)))?;
                    return Err(WRITE_NOT_COVERED.into());
                }
            }
        };
        let mut build = |id: u64, wire: Wire, deadline: u64, sibling| -> Result<Self> {
            let watchdog = watchdog.clone();
            let authority_path = authority_path.clone();
            let waker = waker.clone();
            let commands = commands.clone();
            // Each leg retains its own exposure bound even when the other
            // deadline is shorter. Both consume the original clock budget.
            let admission_ns = remaining.min(deadline.saturating_sub(before));
            let window_ns = admission_ns.checked_add(timeout_ns)
                .ok_or("asynchronous completion window overflow")?;
            let completion_deadline_ns = before.checked_add(window_ns)
                .ok_or("asynchronous completion deadline overflow")?;
            let completion_deadline = attempted.checked_add(std::time::Duration::from_nanos(window_ns))
                .ok_or("asynchronous completion deadline overflow")?;
            let handoff = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(
                if paused || durable_attempt.is_some() { WRITE_PAUSED } else { WRITE_PERMITTED },
            ));
            let live_deadline = std::sync::Arc::new(std::sync::Mutex::new(deadline));
            let sent_ns = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            // A ws-fapi write the transport refused to send (`NotSent`): nothing
            // left the process for it, although its socket handoff had started.
            let not_sent = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let maximum_response_bytes = options.maximum_response_bytes;
            let writer = match wire {
                // The ordinary command: handed to the one long-lived command
                // connection from this (the service) thread when its permit is
                // given, under the same final checks; no thread of its own.
                Wire::Ws { params } => Writer::Ws(std::sync::Mutex::new(WsWriter {
                    commands: commands.ok_or("ws-fapi write without its command channel")?,
                    authority: options.authority.clone(),
                    owner: options.owner.to_owned(),
                    term: options.term,
                    watchdog,
                    increasing,
                    clock: clock.clone(),
                    before,
                    maximum_admission_ns: admission_ns,
                    timeout_ns,
                    completion_deadline_ns,
                    command_id: id,
                    attempt: durable_attempt,
                    params,
                    sent: None,
                    sibling,
                    result: None,
                })),
                // A protective REST write: its blocking HTTP request runs on a
                // worker of its own, off the service thread.
                Wire::Rest(request) => {
                    let client = client.clone();
                    let credentials = credentials.clone();
                    let worker_clock = clock.clone();
                    let owner = options.owner.to_owned();
                    let term = options.term;
                    let maximum_admission_ns = admission_ns;
                    let timestamp_ms = options.timestamp_ms;
                    let worker_handoff = handoff.clone();
                    let worker_deadline = live_deadline.clone();
                    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
                    let worker_waker = waker.clone();
                    let worker_sent = sent_ns.clone();
                    let spawned = std::thread::Builder::new()
                        .name("order-write".into())
                        .spawn(move || {
                            crate::model_lifecycle::placement::leave_event_core();
                            let result = (|| loop {
                                use std::sync::atomic::Ordering;
                                let after = worker_clock.now_ns()?;
                                if after < before
                                    || after.saturating_sub(before) > maximum_admission_ns
                                    || after >= deadline
                                {
                                    return Err("asynchronous write permit expired".into());
                                }
                                match worker_handoff.load(Ordering::Acquire) {
                                    WRITE_PAUSED => {
                                        // Never wait holding the authority lease. An unpark
                                        // racing this park leaves a token for it.
                                        std::thread::park_timeout(completion_deadline.saturating_duration_since(std::time::Instant::now()));
                                        continue;
                                    }
                                    WRITE_PERMITTED => (),
                                    _ => return Err("asynchronous write revoked".into()),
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
                                let limit = worker_deadline.lock().map_err(|_| "dispatch gate poisoned")?;
                                let final_now = worker_clock.now_ns()?;
                                let final_sample = worker_clock.fencing_sample()?;
                                if !final_window(before, maximum_admission_ns, timeout_ns, *limit, final_now, &sample, &final_sample, &guard.lease, protector_deadline) {
                                    return Err("asynchronous final write window expired".into());
                                }
                                // The successful state transition is the start of the
                                // socket attempt. Cancellation cannot win afterward.
                                match worker_handoff.compare_exchange(WRITE_PERMITTED, WRITE_STARTED, Ordering::AcqRel, Ordering::Acquire) {
                                    Ok(_) => {
                                        drop(limit);
                                        // The moment the write leaves for its socket is
                                        // a fact of the command (`Event::Sent`): stored
                                        // first, then the wake, so the service thread
                                        // commits it on its next turn.
                                        worker_sent.store(final_now, Ordering::Release);
                                        if let Some(waker) = &waker { waker.wake(); }
                                        return client.request(
                                            &request.method,
                                            &request.path,
                                            &request.parameters,
                                            Some(&credentials),
                                            timestamp_ms,
                                        );
                                    }
                                    Err(WRITE_PAUSED) => continue,
                                    Err(_) => return Err("asynchronous write revoked".into()),
                                }
                            })();
                            let result = result.map(|response| (response, worker_clock.now_ns().ok()));
                            let _ = sender.send(result);
                            // The response (or the refusal) is applied on the service
                            // thread's next turn: start that turn now.
                            if let Some(waker) = &worker_waker { waker.wake(); }
                        });
                    let Ok(worker) = spawned else {
                        // `spawn` returns an error only when the closure was not started,
                        // so there is no socket attempt to reconcile. Persist that exact
                        // local no-send fact before surfacing the infrastructure failure.
                        engine.apply(Event::Receipt(refusal(
                            id,
                            "not-sent: order worker could not start".into(),
                            None,
                        )))?;
                        return Err("order worker could not start; command durably recorded not-sent".into());
                    };
                    Writer::Thread { worker: worker.thread().clone(), receiver }
                }
            };
            let dispatch = Self {
                id,
                admission: None,
                decision_ingress_ns: None,
                binding: binding.clone(),
                accounting_time: options.accounting_time,
                maximum_response_bytes,
                handoff,
                writer,
                permit_sample_ns: std::sync::atomic::AtomicU64::new(0),
                sent_ns,
                not_sent,
                ws,
                sent_recorded: false,
                deadline: live_deadline,
                finished: false,
                rest_reserve_ns,
                completion_deadline,
                completion_deadline_ns,
                cancel,
                attempt_ns: before,
                durable_wait_ns,
                publish_ns,
                response_ns: None,
            };
            // A write permitted from its admission goes now.
            dispatch.send_permitted();
            Ok(dispatch)
        };
        let first = build(id, wire, deadline, sibling)?;
        let second = paired.map(|(next, payload, expiry)| build(next, payload, expiry, None)).transpose()?;
        Ok(Admission::Staged(first, second))
    }

    /// The local times of this write so far (`SendTrace`).
    pub(crate) fn trace(&self) -> SendTrace {
        let send_ns = self.sent_ns.load(std::sync::atomic::Ordering::Acquire);
        let permit = if self.ws {
            self.permit_sample_ns.load(std::sync::atomic::Ordering::Acquire)
        } else { send_ns };
        SendTrace {
            permit_sample_ns: (permit != 0).then_some(permit),
            command_id: self.id,
            admission: self.admission,
            decision_ingress_ns: self.decision_ingress_ns,
            attempt_ns: self.attempt_ns,
            durable_wait_ns: self.durable_wait_ns,
            publish_ns: self.publish_ns,
            send_ns: (send_ns != 0).then_some(send_ns),
            response_ns: self.response_ns,
            ws: self.ws,
        }
    }

    pub(crate) fn bind_decision_ingress(&mut self, receive_ns: Option<u64>) {
        self.decision_ingress_ns = receive_ns;
    }

    /// The write has not been handed to its socket and has not been
    /// revoked: a check may still stop it.
    pub fn unsent(&self) -> bool {
        !self.finished && matches!(self.handoff.load(std::sync::atomic::Ordering::Acquire), WRITE_PERMITTED | WRITE_PAUSED)
    }
    pub(crate) fn resume(&self) -> bool {
        use std::sync::atomic::Ordering;
        if self.handoff.compare_exchange(WRITE_PAUSED, WRITE_PERMITTED, Ordering::AcqRel, Ordering::Acquire).is_ok() {
            match &self.writer {
                Writer::Thread { worker, .. } => worker.unpark(),
                Writer::Ws(_) => self.send_permitted(),
            }
            return true;
        }
        false
    }

    /// An ordinary ws-fapi write whose permit is given goes to its
    /// connection now (`WsWriter::send_permitted`); a REST write's worker
    /// sends on its own.
    fn send_permitted(&self) {
        if let Writer::Ws(writer) = &self.writer {
            writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
                .send_permitted(&self.handoff, &self.deadline, &self.permit_sample_ns, &self.sent_ns, &self.not_sent);
        }
    }
    /// Only the reactor can release a staged attempt. Keep the fence on
    /// clock, durability or refresh errors. A revoked write still needs
    /// its durable terminal record, but cannot reach the socket.
    pub(crate) fn revalidate(
        &mut self, engine: &mut Engine,
        refresh: impl FnOnce(&mut Engine) -> Result<u64>,
    ) -> Result<Option<String>> {
        let now = refresh(engine)?;
        let revoked = match self.recheck(engine.state(), now) {
            Err(reason) if self.cancel_unsent() => {
                if let Writer::Ws(writer)=&self.writer {
                    let mut writer=writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    writer.result=Some(Err(reason.clone()));
                }
                Some(reason)
            },
            _ => None,
        };
        Ok(revoked)
    }
    /// Commit the time the write was handed to its socket, once the
    /// worker has reported it and before anything the venue answered is
    /// applied: the command's clock at the venue starts there, not at its
    /// attempt, which precedes it by an fsync and a re-check.
    pub(crate) fn record_sent(&mut self, engine: &mut Engine) -> Result<()> {
        if self.sent_recorded {
            return Ok(());
        }
        let sent_ns = self.sent_ns.load(std::sync::atomic::Ordering::Acquire);
        if sent_ns == 0 {
            return Ok(());
        }
        // The writer's clock is the service clock the attempt was stamped
        // with; a handoff that does not follow that attempt is reported
        // and left out, not made a fault of the order path.
        let follows = engine.state().commands.get(&self.id).is_some_and(|intent| {
            intent.sent_ns.is_none() && intent.attempted_ns.is_some_and(|attempted| attempted <= sent_ns)
        });
        if !follows {
            self.sent_recorded = true;
            eprintln!("command {}: socket handoff at {sent_ns} ns does not follow its attempt; not recorded", self.id);
            return Ok(());
        }
        engine.apply(Event::Sent { command_id: self.id, sent_ns })?;
        self.sent_recorded = true;
        Ok(())
    }
    pub(crate) fn is_cancel(&self) -> bool {
        self.cancel
    }
    pub(crate) fn command_id(&self) -> u64 {
        self.id
    }
    /// Only a completed WS handoff has released the sending authority.
    /// A paused writer, worker thread or uncertain handoff owns its slot.
    pub(crate) fn ws_handoff(&self) -> Option<(u64, crate::network::command::Handoff)> {
        let Writer::Ws(writer) = &self.writer else { return None };
        let writer = writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        Some((self.id, writer.sent.clone()?))
    }

    pub(crate) fn bind_peer(&self, peer: Option<(u64,crate::network::command::Handoff)>) {
        if let Writer::Ws(writer) = &self.writer {
            writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sibling=peer;
        }
    }
    pub(crate) fn awaiting_ws_answer(&self) -> bool {
        self.ws && !self.finished && self.sent_recorded
            && self.sent_ns.load(std::sync::atomic::Ordering::Acquire) != 0
            && !self.not_sent.load(std::sync::atomic::Ordering::Acquire)
            && std::time::Instant::now() < self.completion_deadline
    }
    /// Revalidate before handoff after durable admission.
    fn recheck(&self, state: &mm_core::engine::State, now_ns: u64) -> Result<()> {
        state.attempt_still_admissible(self.id, now_ns)?;
        let deadline = write_deadline(state, self.id, self.rest_reserve_ns)?;
        let mut limit = self.deadline.lock().map_err(|_| "dispatch gate poisoned")?;
        *limit = (*limit).min(deadline);
        if now_ns >= *limit {
            return Err(WRITE_NOT_COVERED.into());
        }
        Ok(())
    }
    pub fn cancel_unsent(&self) -> bool {
        use std::sync::atomic::Ordering;
        let revoked = self.handoff.try_update(Ordering::AcqRel, Ordering::Acquire, |s| {
            matches!(s, WRITE_PAUSED | WRITE_PERMITTED).then_some(WRITE_REVOKED)
        }).is_ok();
        if revoked && let Writer::Thread { worker, .. } = &self.writer {
            worker.unpark();
        }
        revoked
    }
    pub(crate) fn poll(&mut self, engine: &mut Engine) -> Result<Option<DispatchOutcome>> {
        if self.finished {
            return Ok(None);
        }
        self.record_sent(engine)?;
        let polled = match &self.writer {
            Writer::Thread { receiver, .. } => receiver.try_recv(),
            Writer::Ws(writer) => {
                // A permit given since the last call (a hold released, the
                // Attempt made durable) is taken up first.
                self.send_permitted();
                let mut writer = writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                writer.take(&self.handoff, self.completion_deadline).ok_or(std::sync::mpsc::TryRecvError::Empty)
            }
        };
        // Inline dispatch can publish its handoff during this poll. Record
        // it before applying an immediately available venue response.
        self.record_sent(engine)?;
        let result = match polled {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => {
                // WsWriter owns expiry and retires its own waiter. If
                // record_sent crossed the deadline, poll it again instead
                // of reporting a stalled thread and leaking that waiter.
                if matches!(&self.writer, Writer::Ws(_))
                    || std::time::Instant::now() < self.completion_deadline
                {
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
        let mut response_hash = None;
        let uncertainty = match result {
            Ok((raw, receive_ns)) => {
                self.response_ns = receive_ns;
                let payload = serde_json::to_vec(&raw).map_err(|e| e.to_string())?;
                if payload.len() <= self.maximum_response_bytes {
                    let evidence_hash = hash(&payload);
                    // The unique Core WAL retains the exact response before
                    // counters or a command receipt derive facts from it.
                    engine.apply(Event::TransportResponse {
                        command_id: self.id,
                        payload,
                    })?;
                    // The receive stamp and the attempt share the service
                    // clock. Poll latency and WAL work say nothing about
                    // whether a venue answer met its deadline.
                    let sent_ns = self.sent_ns.load(std::sync::atomic::Ordering::Acquire);
                    let uncertainty = if let Some(at) = receive_ns.filter(|&at|
                        sent_ns != 0 && at >= sent_ns && at < self.completion_deadline_ns)
                    {
                        let body = raw.json("invalid order response").ok();
                        apply_usage(engine, &raw, self.accounting_time, Some(format!("core/{}", self.id)),
                            raw.usage_or_else(|| raw.usage_of(body.as_deref())))?;
                        if !raw.complete {
                            Some("incomplete order response requires reconciliation".into())
                        } else if awaiting_response(engine, self.id) {
                            settle(engine, &self.binding, self.id, raw.status, body.as_deref(), &evidence_hash, at)?
                        } else {
                            Some("order write requires private/query reconciliation".into())
                        }
                    } else {
                        record_restrictions(engine, &raw)?;
                        Some("order response arrived outside bounded completion window".into())
                    };
                    response_hash = Some(evidence_hash);
                    uncertainty
                } else {
                    record_restrictions(engine, &raw)?;
                    Some("order response outside bounded evidence contract".into())
                }
            }
            // The worker stopped before the socket handoff: nothing was sent,
            // so nothing can exist at the exchange.
            Err(reason)
                if (self.handoff.load(std::sync::atomic::Ordering::Acquire) != WRITE_STARTED
                    || self.not_sent.load(std::sync::atomic::Ordering::Acquire))
                    && engine.state().commands.get(&self.id).is_some_and(|intent| {
                        matches!(
                            intent.status,
                            CommandStatus::Attempted | CommandStatus::Unknown
                        )
                    }) =>
            {
                engine.apply(Event::Receipt(refusal(self.id, format!("not-sent:{reason}"), None)))?;
                None
            }
            Err(reason) => Some(reason),
        };
        if uncertainty.is_some() && awaiting_response(engine, self.id) {
            engine.apply(Event::Timeout {
                command_id: self.id,
            })?;
        }
        Ok(Some(DispatchOutcome {
            command_id: self.id,
            sent: self.handoff.load(std::sync::atomic::Ordering::Acquire) == WRITE_STARTED
                && !self.not_sent.load(std::sync::atomic::Ordering::Acquire),
            response_hash,
            uncertainty,
        }))
    }
}
/// The WAL owns the response bytes. The log only needs the receipt binding.
pub(crate) struct DispatchOutcome {
    pub command_id: u64,
    pub sent: bool,
    pub response_hash: Option<String>,
    pub uncertainty: Option<String>,
}

impl Drop for AsyncDispatch {
    fn drop(&mut self) {
        self.cancel_unsent();
    }
}
