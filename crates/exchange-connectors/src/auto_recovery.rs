//! Automatic bounded account/history recovery. No state is unlocked until the
//! independent account valuation, history since the last reconciled watermark
//! and private overlap agree. Each cycle reads only from that durable watermark
//! (minus an overlap) so its cost does not grow with runtime.
use crate::{
    Result, binance_account,
    binance_history::{FundingPager, Kind, Pager},
    binance_history_facts,
    execution::Binding,
    reconcile::Coverage,
    rest::{Query, Response},
    session::Session,
};
use mm_core::engine::{AccountHealth, Engine, Event};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// Core evidence source whose sequence is the wall-clock ms through which
/// history was last reconciled cleanly. Journaled like any other frame, so it
/// survives restart; it never starts with `private/` and is not an overlap cursor.
pub const HISTORY_SOURCE: &str = "recovery/history";
/// A rejected rules/limits observation leaves the source unavailable and the
/// bounded recovery loop active so protection and reconciliation continue.
pub const EXCHANGE_FACTS_UNAVAILABLE: &str = "current exchange facts unavailable";
/// Re-read this much history before the watermark: covers venue publication
/// delay and local/exchange clock skew. Re-read rows are idempotent in core.
pub const OVERLAP_MS: u64 = 5 * 60_000;

/// Reconciled watermark from committed core state, if any.
pub fn reconciled_through(state: &mm_core::engine::State) -> Option<u64> {
    state
        .source_sequences
        .get(HISTORY_SOURCE)
        .map(|(ms, _)| *ms)
}

/// First history time this cycle must read. Fails with an explicit retention
/// gap instead of reading a range the venue no longer serves.
pub fn history_since(policy: &Policy, state: &mm_core::engine::State, end_ms: u64) -> Result<u64> {
    let since = reconciled_through(state).map_or(policy.inception_ms, |through| {
        through.saturating_sub(OVERLAP_MS).max(policy.inception_ms)
    });
    // A later history watermark cannot certify an older unresolved Post.
    // Bind the rewind to the reservation of the actual attempt.
    let since = state.outstanding_attempts().filter_map(|(command, intent)| {
        if !matches!(intent.command.action, mm_core::joint::control::Action::Post { .. }) {
            return None;
        }
        state.requests.budget.reservations.get(&format!("core/{command}"))
            .filter(|r| Some(r.serial) == intent.request_serial)
            .map(|r| r.interval.lower_ms.max(policy.inception_ms))
    }).fold(since, u64::min);
    if since >= end_ms {
        return Err("recovery boundary does not follow reconciled watermark".into());
    }
    let floor = crate::binance_history::binance_retention_floor(end_ms);
    if since < floor {
        return Err(format!(
            "history retention gap: recovery needs history since {since} ms but the venue \
             retains only since {floor} ms; operator re-baseline required"
        ));
    }
    Ok(since)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// First event included in the configured initial cash/position boundary.
    pub inception_ms: u64,
    /// Period of light refreshes that renew account health: derived
    /// (`daemon::derive_recovery_cadence`), the longest that still renews
    /// health before it expires; never configured.
    #[serde(skip)]
    pub refresh_ms: u64,
    pub health_ttl_ms: u64,
    pub maximum_cycle_ms: u64,
    /// Split recovery: light refreshes every `refresh_ms`, full
    /// reconciliations on their own, longer cadence.
    pub light: LightPolicy,
}
/// Cadence of full reconciliations when light refreshes renew health
/// between them. A light refresh reads only the current state (account,
/// positions, ordinary/algo orders, mark and account/symbol configuration)
/// and renews health only while the last
/// clean full reconciliation is younger than `full_valid_ms`, no halt a
/// full reconciliation clears is latched (private stream gap or loss,
/// account_refresh_required, ...) and the private stream showed no
/// account event during its reads. Anything else is a full one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LightPolicy {
    /// A full reconciliation is due this long after the last clean one
    /// completed: derived, `full_valid_ms − health_ttl_ms`, the latest that
    /// lets the last light refresh before it grant its whole health.
    /// Account events, light-refresh differences and failed cycles start
    /// one earlier (event-driven); light refreshes keep renewing health
    /// while it is attempted, up to `full_valid_ms`.
    #[serde(skip)]
    pub full_refresh_ms: u64,
    /// Full cycles start at most once per this period, whatever triggers
    /// them: derived, the shortest period whose load with the light
    /// refreshes and deadman renewals leaves every
    /// request dimension its standing reserve
    /// (`daemon::derive_recovery_cadence`).
    #[serde(skip)]
    pub full_spacing_ms: u64,
    /// The longest age of the last clean full reconciliation at which
    /// health is still granted; a light refresh's health never outlasts it.
    pub full_valid_ms: u64,
}
/// The longest `LightPolicy::full_valid_ms`: account history, fees and
/// funding are re-read at least every 15 minutes.
pub const MAXIMUM_FULL_VALID_MS: u64 = 15 * 60_000;
/// A cycle that would wait past `Policy::maximum_cycle_ms`.
pub(crate) const CYCLE_EXPIRED: &str = "recovery cycle exceeded declared time bound";
impl Policy {
    /// Whether a cycle begun at `started_ns` may no longer wait at `now_ns`.
    ///
    /// `maximum_cycle_ms` bounds how long a cycle waits for its evidence
    /// (a read in flight, the private frame after the reads, a fresh
    /// transport), so that a cycle that cannot complete is given up and the
    /// next one starts: `daemon::derive_network_timing` counts on a commit
    /// within one bound of its start. It is not what keeps the evidence
    /// fresh: the health a cycle grants ends `health_ttl_ms` after
    /// `started_ns`, before any read was sent, however long the cycle took,
    /// and is refused once that is not in the future (`grant_health`,
    /// `light_health_until`). So a step first collects what has already
    /// arrived and sends nothing new once the bound has passed
    /// (`RecoveryTransport::collect_only`); the cycle is given up only if
    /// it would still have to wait. A cycle whose evidence is complete
    /// commits: giving it up because the event thread reached the step a
    /// few ms late renewed nothing and read everything again (Tokyo
    /// 2026-12-17: 24 of 48 expiries in `Commit`, 960–998 ms into 950).
    fn cycle_expired(&self, started_ns: u64, now_ns: u64) -> Result<bool> {
        Ok(now_ns < started_ns || now_ns - started_ns >
            self.maximum_cycle_ms.checked_mul(1_000_000).ok_or("recovery deadline overflow")?)
    }

    pub fn validate(&self) -> Result<()> {
        if self.refresh_ms == 0
            || self.health_ttl_ms <= self.refresh_ms
            || self.maximum_cycle_ms == 0
        {
            return Err("invalid recovery coverage/freshness policy".into());
        }
        self.light.validate(self)
    }
}
impl LightPolicy {
    fn validate(&self, policy: &Policy) -> Result<()> {
        let LightPolicy {
            full_refresh_ms: full,
            full_spacing_ms: spacing,
            full_valid_ms: valid,
        } = *self;
        let refresh = policy.refresh_ms;
        if spacing <= refresh || spacing <= policy.maximum_cycle_ms {
            return Err(format!(
                "recovery.light.full_spacing_ms ({spacing}) must exceed recovery.refresh_ms \
                 ({refresh}) and recovery.maximum_cycle_ms ({})",
                policy.maximum_cycle_ms
            ));
        }
        if full < spacing {
            return Err(format!(
                "recovery.light.full_refresh_ms ({full}) is below full_spacing_ms ({spacing})"
            ));
        }
        // The last light refresh before a full one is due may grant health
        // for health_ttl_ms; it must not be cut short by the cap.
        let needed = full.saturating_add(policy.health_ttl_ms);
        if valid < needed || valid > MAXIMUM_FULL_VALID_MS {
            return Err(format!(
                "recovery.light.full_valid_ms ({valid}) must be at least full_refresh_ms \
                 ({full}) + recovery.health_ttl_ms ({}) = {needed} and at most \
                 {MAXIMUM_FULL_VALID_MS}",
                policy.health_ttl_ms
            ));
        }
        Ok(())
    }
}
/// The answers of one wave of reads, by position; a tolerated refusal is
/// an answer too.
type Answers = Vec<Option<std::result::Result<Response, String>>>;
/// Independent reads keep their answers until the wave completes. Only
/// order lookups may treat a rejected read as an inconclusive answer.
fn read_wave(
    engine: &mut Engine,
    binding: &Binding,
    io: &mut crate::driver::RecoveryTransport<'_>,
    queries: &[(Query, Option<String>)],
    answers: &mut Answers,
    light: bool,
    mut closing: Option<(&Session, &mut Option<u64>)>,
) -> Result<bool> {
    if answers.len() != queries.len() {
        if !answers.is_empty() {
            return Err("recovery query set changed during wave".into());
        }
        answers.resize_with(queries.len(), || None);
    }
    let mut waiting = false;
    let mut refused = None;
    // Start exchangeInfo early. It is independent and typically has the
    // largest response. Keep the canonical evidence indices and validation.
    let first = queries.iter().position(|(q, _)| matches!(q, Query::Instruments));
    let mut paired = answers.iter().take(2).filter(|a| matches!(a, Some(Ok(_)))).count();
    for index in first.into_iter().chain((0..queries.len()).filter(|&n| Some(n) != first)) {
        let (query, client_id) = &queries[index];
        let answer = &mut answers[index];
        if answer.is_some() || refused.is_some() {
            continue;
        }
        let read = if light && client_id.is_none() && matches!(query, Query::Account | Query::Positions) {
            io.account_read(engine, binding, *query)
        } else {
            io.query(engine, binding, *query, client_id.as_deref())
        };
        match read {
            Ok(response) => {
                // Validate on arrival, even while another response is pending.
                // A light wave reports a control failure as an escalation.
                let control = match query {
                    Query::AccountConfig => binance_account::account_mode(binding, &response.body),
                    Query::SymbolConfig => binance_account::symbol_mode(binding, &response.body),
                    Query::ApiTradingStatus => binance_account::api_trading_status(&response.body)
                        .and_then(|locked| if locked {
                            Err("Binance account quantitative-trading status is locked".into())
                        } else {
                            Ok(())
                        }),
                    Query::OrderRateLimit => {
                        let limits = crate::binance_request_load::parse_order_rate_limits(&response.body)?;
                        crate::binance_request_load::validate_order_rate_limits(&limits, &engine.state().requests)
                    }
                    _ => Ok(()),
                };
                if let Err(reason) = control {
                    if !light {
                        return Err(reason);
                    }
                    *answer = Some(Err(reason));
                    return Ok(false);
                }
                *answer = Some(Ok(response));
                // Overlap private transport proof with Mark settlement and
                // account decoding. Commit still checks both decoded facts,
                // private cursors, TTL and the post-read transport watermark.
                if index < 2 && let Some((session, cursor)) = closing.as_mut() {
                    paired += 1;
                    if paired == 2 && cursor.is_none() {
                        **cursor = Some(request_private_cut(engine, session));
                    }
                }
            }
            Err(reason) if reason == crate::service::READ_PENDING => waiting = true,
            Err(reason) if crate::driver::budget_refused(&reason) => refused = Some(reason),
            Err(reason) if matches!(query, Query::Order)
                && (reason == crate::service::QUERY_REJECTED || reason == crate::service::ORDER_ABSENT) => *answer = Some(Err(reason)),
            Err(reason) if matches!(query, Query::Instruments) => {
                engine.apply(Event::AuthorityUnavailable {
                    endpoint: "/fapi/v1/exchangeInfo".into(),
                    reason: reason.clone(),
                    now_ns: io.now_ns()?.max(engine.state().clock_ns),
                })?;
                return Err(reason);
            }
            Err(reason) => return Err(reason),
        }
    }
    if let Some(reason) = refused
        && !waiting
    {
        return Err(reason);
    }
    Ok(answers.iter().all(Option::is_some))
}
/// The response of an answered read that could not be refused.
fn answered(answers: &Answers, index: usize) -> Result<&Response> {
    match answers.get(index) {
        Some(Some(Ok(response))) => Ok(response),
        _ => Err("recovery read answer absent".into()),
    }
}
/// A position can arrive before the account. Validate it immediately and
/// retain the decoded row (including a proven flat account) until paired.
#[derive(Default)]
struct AccountPair {
    position: Option<Option<Value>>,
    observed: Option<binance_account::Observation>,
}
impl AccountPair {
    fn observe(&mut self, binding: &Binding, answers: &Answers) -> Result<()> {
        if self.observed.is_some() || answers[1].is_none() {
            return Ok(());
        }
        let positions = answered(answers, 1)?;
        if self.position.is_none() {
            self.position = Some(binance_account::validated_position(binding, &positions.body)?);
        }
        if answers[0].is_some() {
            let account = answered(answers, 0)?;
            self.observed = Some(binance_account::decode(
                binding, &account.body, self.position.take().ok_or("position response absent")?,
                vec![account.body_sha256(), positions.body_sha256()],
            )?);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Pending,
    Recovered,
    /// A private order or execution overtook the read wave. No snapshot
    /// was applied. The previous full proof keeps its original expiry.
    PrivateActivity,
    AccountChanged,
}
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// Together (`opening_queries`): account and positions before the
    /// listings, the open orders, the account permission, modes and margin
    /// type, the Funding adjustment and the instrument rules (when due).
    /// None of them reads another's answer; each is validated on arrival
    /// or when the wave is complete, before anything later is sent. As
    /// three waves (modes, then account, then open orders) the cycle paid
    /// three round trips for reads the light refresh has always sent
    /// together.
    Opening,
    /// One history shard per kind at a time, together with the conditional
    /// orders and the brackets: a history read is always after the
    /// open-orders snapshot of the opening wave, so an order it shows
    /// closed that the snapshot listed is a change during the reads
    /// (`merge_active`).
    Listing,
    /// Together: the individual order lookups.
    Lookups,
    /// Together: account and positions after the listings, and the mark.
    AccountAfter,
    Commit,
    Done,
}
pub struct Recovery {
    policy: Policy,
    stage: Stage,
    started_ns: u64,
    end_ms: u64,
    history_start_ms: Option<u64>,
    account_before: AccountPair,
    active_orders: Vec<crate::private::Order>,
    account_after: AccountPair,
    /// Remaining (kind, since, before) shards; `None` until planned.
    plan: Option<VecDeque<(Kind, u64, u64)>>,
    /// Client ids still to query individually (Binance pre-window orders).
    lookups: Vec<(Query, Option<String>)>,
    orders: Vec<crate::private::Order>,
    order_rows: Vec<Value>,
    fill_rows: Vec<Value>,
    cash_rows: Vec<Value>,
    hashes: Vec<String>,
    mark: Option<i64>,
    /// Binance: how many ACCOUNT_CONFIG_UPDATE frames the kernel had applied
    /// when this cycle began reading the account modes. A later one means
    /// the modes it proved may be stale: the cycle does not commit.
    config_updates_at_proof: Option<u64>,
    /// Private source cursors (kernel frame counts) when this cycle began
    /// reading the account, before the first account read.
    watermarks_before: Option<BTreeMap<String, u64>>,
    /// `private/transport` cursor when the last account read completed.
    /// The commit waits for a private frame after it: the private stream
    /// was demonstrably alive after the REST snapshot, so it covers it.
    transport_after_reads: Option<u64>,
    /// History kinds whose shards were not all read to their end (the page
    /// budget ran out): reported to the kernel as not complete.
    incomplete: BTreeSet<&'static str>,
    /// The query set cannot change while responses are arriving.
    opening_queries: Vec<(Query, Option<String>)>,
    opening: Answers,
    after: Answers,
    lookup_answers: Answers,
    /// Managed orders whose individual lookup in this cycle the venue
    /// answered with "no such order" (`service::ORDER_ABSENT`).
    absent_orders: Vec<u64>,
    // Old terminal returned only by a point lookup. No matching order in
    // either the history window or the active snapshot (lookup_candidates).
    historical_names: BTreeMap<u64, String>,
    /// The symbol's open conditional (algo) orders were read this cycle.
    algo_orders_read: bool,
    /// The account's maintenance brackets were read and matched this cycle.
    brackets_hash: Option<String>,
    /// History pagers in flight, at most one per kind.
    pagers: Vec<Pager>,
    /// Evidence hashes of completed history shards, by plan position.
    history_hashes: BTreeMap<usize, Vec<String>>,
    /// Plan position of each pager in flight.
    pager_slots: Vec<usize>,
    funding_pager: Option<FundingPager>,
    adjusted_funding_interval_ms: Option<u64>,
    adjusted_funding_rate_bounds: Option<(i128, i128)>,
}
/// Private source cursors (kernel frame counts) of `state`, excluding the
/// recovery's own history source.
fn account_cursors(state: &mm_core::engine::State) -> BTreeMap<String, u64> {
    state
        .source_sequences
        .iter()
        .filter(|(s, _)| s.starts_with("private/") && !matches!(s.as_str(), "private/history" | "private/transport"))
        .map(|(s, (n, _))| (s.clone(), *n))
        .collect()
}
fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Orders => "orders",
        Kind::Fills => "fills",
        Kind::Cash => "cash",
    }
}
/// The private overlap a commit requires: every private source at least
/// where it was before the account reads, and the private transport past
/// where it was when they ended (one more frame). Kernel frame counts.
pub fn overlap_watermarks(
    before: &BTreeMap<String, u64>,
    transport_after_reads: u64,
) -> Result<BTreeMap<String, u64>> {
    let mut watermarks = before.clone();
    watermarks.insert(
        "private/transport".into(),
        transport_after_reads
            .checked_add(1)
            .ok_or("transport watermark overflow")?,
    );
    Ok(watermarks)
}
/// Positions in `opening_queries`. Account and positions are first:
/// `AccountPair::observe` reads them there, as in every other wave.
const OPENING_OPEN_ORDERS: usize = 2;
const OPENING_ACCOUNT_CONFIG: usize = 3;
const OPENING_SYMBOL_CONFIG: usize = 4;
const OPENING_FUNDING_INFO: usize = 5;
const OPENING_RULES: usize = 8;
pub(crate) const MAX_OPENING_READS:usize=OPENING_RULES+1;
const CLOSING_READS:[(Query,Option<String>);3]=[(Query::Account,None),(Query::Positions,None),(Query::Mark,None)];
/// The first wave of a full cycle, in sending order: the reads later reads
/// wait for (account, open orders, Funding adjustment) before the ones that
/// are only validated.
fn opening_queries(read_rules: bool) -> Vec<(Query, Option<String>)> {
    let mut queries = vec![
        (Query::Account, None),
        (Query::Positions, None),
        (Query::OpenOrders, None),
        (Query::AccountConfig, None),
        (Query::SymbolConfig, None),
        (Query::FundingInfo, None),
        (Query::ApiTradingStatus, None),
        (Query::OrderRateLimit, None),
    ];
    if read_rules {
        queries.push((Query::Instruments, None));
    }
    queries
}

impl Recovery {
    pub(crate) fn new(
        policy: Policy, started_ns: u64, end_ms: u64, read_rules: bool,
    ) -> Result<Self> {
        if end_ms <= policy.inception_ms {
            return Err("recovery boundary is not after inception".into());
        }
        Ok(Self {
            policy,
            stage: Stage::Opening,
            started_ns,
            end_ms,
            history_start_ms: None,
            account_before: AccountPair::default(),
            active_orders: vec![],
            account_after: AccountPair::default(),
            plan: None,
            lookups: vec![],
            orders: vec![],
            order_rows: vec![],
            fill_rows: vec![],
            cash_rows: vec![],
            hashes: vec![],
            mark: None,
            config_updates_at_proof: None,
            watermarks_before: None,
            transport_after_reads: None,
            incomplete: BTreeSet::new(),
            opening_queries: opening_queries(read_rules),
            opening: vec![],
            after: vec![],
            lookup_answers: vec![],
            absent_orders: vec![],
            historical_names: BTreeMap::new(),
            algo_orders_read: false,
            brackets_hash: None,
            pagers: vec![],
            history_hashes: BTreeMap::new(),
            pager_slots: vec![],
            funding_pager: None,
            adjusted_funding_interval_ms: None,
            adjusted_funding_rate_bounds: None,
        })
    }
    pub(crate) fn started_ns(&self) -> u64 {
        self.started_ns
    }

    /// One step of the cycle: the reads of the current wave are sent or
    /// collected.
    pub(crate) fn step(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        io: &mut crate::driver::RecoveryTransport<'_>,
    ) -> Result<Progress> {
        let result = self.step_reads(engine, session, io);
        // A cycle that failed on its transport or its time bound read
        // nothing about the account and committed nothing: the account is
        // exactly as proven as before it. It is retried; existing health
        // runs to its own expiry and light refreshes continue within
        // `full_valid_ms`. Tripping here cleared health and unconfirmed
        // the position for up to `full_spacing_ms` (60 s on Tokyo) each
        // time a full cycle ran a few ms past its bound.
        // Two REST snapshots that disagree because a fill was booked between
        // them are re-read (`Progress::AccountChanged`) without a trip: the
        // account is as proven as before the cycle.
        if let Err(reason) = &result
            && reason != crate::service::READ_PENDING
            && reason != binance_account::SNAPSHOT_CHANGED
            && !crate::driver::budget_refused(reason)
            && !crate::driver::recovery_cycle_failed(reason)
        {
            eprintln!("account refresh required: read step failed: {reason}");
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        if result.as_ref().is_err_and(|e| e == binance_account::SNAPSHOT_CHANGED) {
            self.stage = Stage::Done;
            return Ok(if self.watermarks_before.as_ref().is_some_and(|before|
                own_activity(engine.state(), before, &account_cursors(engine.state())))
            {
                Progress::PrivateActivity
            } else {
                Progress::AccountChanged
            });
        }
        if result.as_ref().is_err_and(|e| e == "account facts expired during recovery") {
            self.stage = Stage::Done;
            return Ok(Progress::AccountChanged);
        }
        result
    }
    fn step_reads(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        io: &mut crate::driver::RecoveryTransport<'_>,
    ) -> Result<Progress> {
        let now = io.now_ns()?;
        // Past the bound the step still collects (`Policy::cycle_expired`).
        let expired = self.policy.cycle_expired(self.started_ns, now)?;
        // A wave whose reads all came back at once (a synchronous
        // transport, or answers already waiting) moves on in the same step;
        // the commit uses a fresh clock reading as soon as the wave completes.
        if !matches!(self.stage, Stage::Commit | Stage::Done) {
            io.collect_only(expired);
            let read = self.read_stages(engine, session, io);
            io.collect_only(false);
            read?;
            if !matches!(self.stage, Stage::Commit) {
                return self.wait(expired, now, "reads");
            }
        }
        match self.stage {
            Stage::Commit => {
                let now = io.now_ns()?;
                let expired = self.policy.cycle_expired(self.started_ns, now)?;
                if !session.private_ready() {
                    return self.wait(expired, now, "private_not_ready");
                }
                let ttl = self
                    .policy
                    .health_ttl_ms
                    .checked_mul(1_000_000)
                    .ok_or("transport TTL overflow")?;
                let Some((public_until, private_until)) = session.transport_deadlines(ttl) else {
                    return self.wait(expired, now, "missing_transport_deadlines");
                };
                if now >= public_until || now >= private_until {
                    return self.wait(expired, now, "expired_transport");
                }
                // Wait (within the cycle bound, `wait`) for the private
                // stream to show it was alive after the account reads,
                // before any of the commit's work. Checked after that work,
                // every step of the wait decoded both account snapshots, rebuilt the
                // order, fill and cash facts and re-applied the history on
                // the event thread; on a starved host the private heartbeat
                // waits in the ingress queue behind that same thread, so the
                // repeated commit work delayed the heartbeat it waited for
                // until the cycle ran past `maximum_cycle_ms`. The light
                // refresh already waits first. Nothing the commit reads
                // changes while it waits: the reads are complete.
                let watermarks = overlap_watermarks(
                    self.watermarks_before
                        .as_ref()
                        .ok_or("pre-read watermarks absent")?,
                    self.transport_after_reads
                        .ok_or("post-read transport cursor absent")?,
                )?;
                if engine
                    .state()
                    .source_sequences
                    .get("private/transport")
                    .is_none_or(|(n, _)| *n < watermarks["private/transport"])
                {
                    return self.wait(expired, now, "post_read_private_frame");
                }

                // A heartbeat proves transport overlap, not that the reads
                // still describe the account. An intervening private event
                // may change orders or margin with identical position/cash.
                // Do not clear its refresh latch using a pre-event snapshot.
                let before_cursors = self.watermarks_before.as_ref().ok_or("pre-read watermarks absent")?;
                let after_cursors = account_cursors(engine.state());
                if before_cursors != &after_cursors {
                    self.stage = Stage::Done;
                    return Ok(if own_activity(engine.state(), before_cursors, &after_cursors) {
                        Progress::PrivateActivity
                    } else {
                        Progress::AccountChanged
                    });
                }
                let before = self.account_before.observed.as_ref().ok_or("account before absent")?;
                let after = self.account_after.observed.as_ref().ok_or("account after absent")?;
                if before.position != after.position
                    || before.equivalent_cash != after.equivalent_cash
                    || self
                        .config_updates_at_proof
                        .is_some_and(|n| n != config_updates(engine.state()))
                {
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
                }
                let binding = &session.binding().clone();
                let orders = std::mem::take(&mut self.orders);
                // An order the open orders listed that a later read has
                // terminal changed during the reads: nothing is committed.
                let Some(orders) = merge_active(orders, &self.active_orders)? else {
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
                };
                // Reject ambiguous ownership before recording any executions
                // or settling attempts. A later snapshot rejection is too late.
                let mut clients = BTreeMap::new();
                let mut managed_ids = BTreeMap::new();
                let mut own = Vec::new();
                let mut external = Vec::new();
                for order in orders {
                    let Some(client) = &order.client_id else {
                        external.push(order);
                        continue;
                    };
                    if clients.insert(order.exchange_order_id.clone(), client.clone()).is_some() {
                        return Err("exchange order ID has multiple history records".into());
                    }
                    if let Ok(id) = binding.order_id(client) {
                        if managed_ids.insert(id, own.len()).is_some() {
                            return Err("managed client ID names multiple exchange orders".into());
                        }
                        own.push(order);
                    } else {
                        external.push(order);
                    }
                }
                let orders = own;
                // Orders this system did not place: no client id, or one
                // outside this deployment's namespace. Binance documents
                // liquidation ("autoclose-"), ADL ("adl_autoclose") and
                // delivery/delisting settlement ("settlement_autoclose-")
                // client ids; a manual order has the venue's own. They are
                // not order evidence of the kernel's orders and never order
                // facts. Identified forced executions book against their
                // native trade IDs without settling managed orders. Unmatched
                // external fills remain unreconciled. An external order still open means activity this
                // system does not control in its dedicated account: the
                // cycle does not commit and the account stays unreconciled.
                // A forced close found in history (ADL, liquidation,
                // settlement) halts new risk with its own cause (#58).
                let mut forced: Vec<&'static str> = external
                    .iter()
                    .filter_map(|o| o.client_id.as_deref())
                    .filter_map(crate::session::forced_close_halt)
                    .collect();
                forced.sort_unstable();
                forced.dedup();
                for reason in forced {
                    engine.apply(mm_core::engine::Event::Trip {
                        reason: reason.into(),
                    })?;
                }
                let (mut fills, trade_history_hash) = binance_history_facts::fills(binding, &self.fill_rows, &clients)?;
                attribute_known_trades(binding, engine.state(), &mut fills)?;
                let mut extra = binance_history_facts::cash(binding, &self.cash_rows)?;
                // A fresh ledger cut over at a flat boundary after the
                // account's earlier history: with no trade, cash event,
                // position or order since inception, the whole wallet is the
                // capital it opens with. Booked once, as a capital event.
                let state = engine.state();
                if self.history_start_ms == Some(self.policy.inception_ms)
                    // Commission and realized P&L are deliberately excluded
                    // from cash facts. Their presence still contradicts an
                    // empty trade history; never capitalize them as deposits.
                    && !self.cash_rows.iter().any(|row| row["asset"].as_str()
                        == Some(binding.contract.identity.settlement_currency.as_str()))
                    && state.ledger.trade_count() == 0
                    && state.ledger.cash_event_count() == 0
                    && state.ledger.position == 0
                    && state.orders.is_empty()
                    && fills.is_empty()
                    && extra.is_empty()
                    && orders.is_empty()
                    && external.is_empty()
                    && after.position == 0
                {
                    extra.push(mm_core::input::Fact::Cash {
                        id: format!(
                            "{}:opening:{}",
                            binding.contract.identity.venue, self.policy.inception_ms
                        ),
                        delta: after.equivalent_cash,
                        residual: 0,
                        capital: true,
                        reported_income_ms: Some(self.policy.inception_ms),
                    });
                }
                let page_rows = crate::binance_history::HISTORY_PAGE_ROWS;
                for chunk in fills.chunks(page_rows) {
                    if !session.apply_history(engine, chunk, &trade_history_hash, vec![], now)? {
                        self.incomplete.insert("fills");
                    }
                }
                let cash_rows = serde_json::to_vec(&self.cash_rows).map_err(|e| e.to_string())?;
                let cash_history_hash = crate::hash(&cash_rows);
                let cash_trading_rows = extra.iter().filter(|fact| {
                    matches!(fact, mm_core::input::Fact::Cash { capital: false, .. })
                }).count();
                if !extra.is_empty() {
                    for group in extra.chunk_by(|left, right| {
                        left.is_funding_cash() == right.is_funding_cash()
                    }) {
                        for chunk in group.chunks(page_rows) {
                            session.apply_history(engine, &[], &cash_history_hash, chunk.to_vec(), now)?;
                        }
                    }
                }
                if fills.is_empty() && extra.is_empty() {
                    session.apply_history(engine, &[], &trade_history_hash, vec![], now)?;
                }
                // Final order statuses are applied only when the accumulated
                // individual execution records agree with cumulative evidence.
                let pending: Vec<_> = engine
                    .state()
                    .outstanding_attempts()
                    .map(|(id, intent)| (id, mm_core::engine::State::command_order_id(&intent.command)))
                    .collect();
                let mut timed_amendments = BTreeSet::new();
                for (id, order_id) in pending {
                    // A command id need not be its target order id. Reconcile
                    // only the unique managed history row for this order.
                    let Some(&index) = managed_ids.get(&order_id) else { continue };
                    if let Ok(receipt) = crate::reconcile::receipt(
                        binding, engine.state(), id, &orders[index], self.started_ns,
                    ) {
                        if receipt.placed_ms.is_some()
                            && matches!(&engine.state().commands[&id].command.action,
                                mm_core::joint::control::Action::Amend { .. })
                        {
                            timed_amendments.insert(binding.client_id(order_id)?);
                        }
                        engine.apply(Event::Receipt(receipt))?;
                    }
                }
                // The cumulative amount was needed before the amendment's
                // book time could be proved. Complete only missing generation
                // metadata established by those new receipts, once per trade.
                if !timed_amendments.is_empty() {
                    let mut seen = BTreeSet::new();
                    for page in fills.chunks(page_rows) {
                        let mut attributed = Vec::new();
                        for fill in page {
                            let Some(client) = fill.client_id.as_ref() else { continue };
                            if !timed_amendments.contains(client) {
                                continue;
                            }
                            let (trade_id, _) = crate::private::trade_identity(
                                binding, &fill.symbol, &fill.external_id,
                            )?;
                            let id = binding.order_id(client)?;
                            if seen.insert(trade_id)
                                && engine.state().ledger.lookup_trade(trade_id)?.is_some_and(|trade| {
                                    trade.managed_order_id == Some(id) && trade.managed_order_generation.is_none()
                                })
                                && crate::private::order_generation(
                                    engine.state(), id, fill.event_ms, Some((fill.side, fill.price)),
                                ).is_some()
                            {
                                attributed.push(fill.clone());
                            }
                        }
                        if !attributed.is_empty() {
                            session.apply_history(engine, &attributed, &trade_history_hash, vec![], now)?;
                        }
                    }
                }
                // A placement whose sender is gone and whose request the
                // venue can no longer accept was never placed when the venue
                // also reports no such order (`unplaced_after_window`).
                for order_id in std::mem::take(&mut self.absent_orders) {
                    for receipt in unplaced_after_window(engine.state(), order_id, self.started_ns) {
                        engine.apply(Event::Receipt(receipt))?;
                    }
                }
                // Point lookup returning an old namesake is NOT a not-found
                // response. Require independent coverage for the entire
                // acceptance window and no unassigned execution in this cut.
                if !self.incomplete.contains("orders") && !self.incomplete.contains("fills")
                    && fills.iter().all(|f| f.client_id.is_some())
                    && let Some(start) = self.history_start_ms
                {
                    for (id, evidence) in std::mem::take(&mut self.historical_names) {
                        let Some(interval) = post_interval(engine.state(), id) else { continue };
                        if start > interval.lower_ms
                            || interval.upper_ms.checked_add(crate::rest::BINANCE_RECV_WINDOW_MS)
                                .is_none_or(|end| end >= self.end_ms)
                            || managed_ids.contains_key(&id)
                        { continue; }
                        let client = binding.client_id(id)?;
                        if fills.iter().any(|f| f.client_id.as_ref() == Some(&client)) { continue; }
                        for mut receipt in unplaced_after_window(engine.state(), id, self.started_ns) {
                            receipt.evidence = format!("not-sent:historical namesake {evidence}; no order or execution in complete history {start}..{}", self.end_ms);
                            engine.apply(Event::Receipt(receipt))?;
                        }
                    }
                }
                close_venue_terminated(binding, engine, &orders)?;
                if external.iter().any(|o| !o.terminal) {
                    engine.apply(Event::Trip {
                        reason: "account_refresh_required".into(),
                    })?;
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
                }
                let mut hashes = std::mem::take(&mut self.hashes);
                hashes.extend(before.evidence_hashes.iter().cloned());
                hashes.extend(after.evidence_hashes.iter().cloned());
                let report = session.recover(
                    engine,
                    Coverage {
                        started_ns: self.started_ns,
                        completed_ns: now,
                        private_watermarks: watermarks,
                        fills_complete: !self.incomplete.contains("fills"),
                        fill_history_ms: self.history_start_ms
                            .filter(|_| !self.incomplete.contains("fills"))
                            .map(|start| [start, self.end_ms]),
                        cash_complete: !self.incomplete.contains("cash"),
                        cash_history: self.history_start_ms
                            .filter(|_| !self.incomplete.contains("cash"))
                            .map(|start| mm_core::recovery::CashHistory {
                                bounds_ms: [start, self.end_ms],
                                evidence_sha256: cash_history_hash,
                                trading_rows: cash_trading_rows,
                            }),
                        orders_complete: !self.incomplete.contains("orders"),
                        equivalent_cash: after.equivalent_cash,
                        equivalent_cash_tolerance: after.equivalent_cash_tolerance,
                        position: after.position,
                        evidence_hashes: hashes,
                    },
                    &orders,
                )?;
                if !report.issues.is_empty() || session.reconcile_clears()
                    .any(|reason| engine.state().halted.contains(reason))
                {
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
                }
                // Advance the watermark only after a clean reconciliation.
                if reconciled_through(engine.state()).is_none_or(|through| self.end_ms > through) {
                    engine.apply(Event::EvidenceFrame(std::sync::Arc::new(mm_core::input::Frame {
                        epoch: 1,
                        run_id: binding.deployment.clone(),
                        identity: binding.contract.identity.clone(),
                        source: HISTORY_SOURCE.into(),
                        sequence: self.end_ms,
                        receive_ns: now,
                        wall_time_ns: 0,
                        exchange_time_ns: None,
                        evidence_hash: crate::hash(
                            serde_json::to_string(&(
                                HISTORY_SOURCE,
                                self.end_ms,
                                &report.snapshot_hash,
                            ))
                            .map_err(|e| e.to_string())?
                            .as_bytes(),
                        ),
                        facts: vec![mm_core::input::Fact::FundingHistory(
                            mm_core::facts::FundingHistory {
                                adjusted_interval_ms: self.adjusted_funding_interval_ms,
                                adjusted_rate_bounds: self.adjusted_funding_rate_bounds,
                                ..self.funding_pager.as_ref().ok_or("missing recovery funding pager")?.history()
                            },
                        )],
                    })))?;
                }
                // A slow history/overlap cycle cannot renew the age of
                // the configuration facts read at its beginning.
                let until = self
                    .started_ns
                    .checked_add(
                        self.policy
                            .health_ttl_ms
                            .checked_mul(1_000_000)
                            .ok_or("health TTL overflow")?,
                    )
                    .ok_or("health TTL overflow")?;
                grant_health(
                    engine,
                    Grant {
                        now,
                        until,
                        mark: self.mark.ok_or("mark absent")?,
                        account: after,
                        public_until,
                        private_until,
                    },
                )?;
                self.stage = Stage::Done;
                Ok(Progress::Recovered)
            }
            Stage::Done => Err("full recovery already finished".into()),
            _ => Ok(Progress::Pending),
        }
    }
}

impl Recovery {
    /// The cycle has to wait for evidence that is not in yet: `Pending`
    /// within the declared bound, given up past it.
    fn wait(&self, expired: bool, now: u64, reason: &str) -> Result<Progress> {
        if expired {
            let missing=|qs:&[(Query,Option<String>)],answers:&Answers|qs.iter().enumerate().filter_map(|(i,(q,_))|
                answers.get(i).is_none_or(Option::is_none).then_some(*q)).collect::<Vec<_>>();
            let pending=match self.stage{
                Stage::Opening=>missing(&self.opening_queries,&self.opening),
                Stage::AccountAfter=>missing(&CLOSING_READS,&self.after),
                Stage::Lookups=>missing(&self.lookups,&self.lookup_answers),
                _=>Vec::new(),
            };
            eprintln!("recovery cycle expired in {:?} after {} ms; reason={reason} pending={pending:?}", self.stage,
                now.saturating_sub(self.started_ns) / 1_000_000);
            return Err(CYCLE_EXPIRED.into());
        }
        Ok(Progress::Pending)
    }
    /// The read stages from the current one, until one has to wait or the
    /// reads are complete (`Stage::Commit`).
    fn read_stages(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        io: &mut crate::driver::RecoveryTransport<'_>,
    ) -> Result<()> {
        loop {
            let before = std::mem::discriminant(&self.stage);
            self.read_stage(engine, session, io)?;
            if std::mem::discriminant(&self.stage) == before
                || matches!(self.stage, Stage::Commit)
            {
                return Ok(());
            }
        }
    }
    /// The reads of the current stage; moves to the next stage once they are
    /// all answered. `Pending` while any is in flight.
    fn read_stage(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        io: &mut crate::driver::RecoveryTransport<'_>,
    ) -> Result<()> {
        let binding = session.binding();
        match self.stage {
            Stage::Opening => {
                if self.plan.is_none() {
                    let since = history_since(&self.policy, engine.state(), self.end_ms)?;
                    let windows = crate::binance_history::binance_windows(since, self.end_ms)?;
                    let mut plan = VecDeque::new();
                    for kind in [Kind::Orders, Kind::Fills, Kind::Cash] {
                        plan.extend(windows.iter().map(|&(since, before)| (kind, since, before)));
                    }
                    self.plan = Some(plan);
                    self.history_start_ms = Some(since);
                }
                if self.config_updates_at_proof.is_none() {
                    self.config_updates_at_proof = Some(config_updates(engine.state()));
                }
                // Before the first read is sent: the private cursors every
                // read of the cycle is fenced by.
                if self.watermarks_before.is_none() {
                    self.watermarks_before = Some(account_cursors(engine.state()));
                }
                let queries = &self.opening_queries;
                let done = read_wave(engine, binding, io, queries, &mut self.opening, false, None)?;
                self.account_before.observe(binding, &self.opening)?;
                if !done {
                    return Ok(());
                }
                let info = answered(&self.opening, OPENING_FUNDING_INFO)?;
                let rows: Vec<serde_json::Value> = serde_json::from_slice(&info.body).map_err(|e| e.to_string())?;
                let mut matching = rows.iter().filter(|row| row["symbol"].as_str() == Some(&binding.contract.identity.instrument));
                let row = matching.next();
                self.adjusted_funding_interval_ms = row.map(|row| {
                    row["fundingIntervalHours"].as_u64().filter(|hours| *hours > 0)
                        .and_then(|hours| hours.checked_mul(3_600_000)).ok_or("invalid adjusted Funding interval")
                }).transpose()?;
                // The rate floor and cap the venue applies to the symbol.
                self.adjusted_funding_rate_bounds = row.map(|row| -> Result<(i128, i128)> {
                    let atoms = |field: &str| -> Result<i128> {
                        let text = row[field].as_str().ok_or_else(|| format!("fundingInfo lacks {field}"))?;
                        mm_core::wide_atoms(text, mm_core::facts::SETTLED_FUNDING_RATE_SCALE)
                    };
                    let (floor, cap) = (atoms("adjustedFundingRateFloor")?, atoms("adjustedFundingRateCap")?);
                    if floor > cap { return Err("fundingInfo floor above cap".into()); }
                    Ok((floor, cap))
                }).transpose()?;
                if matching.next().is_some() { return Err("duplicate Funding adjustment for bound symbol".into()); }
                // Account reconciliation can cover only the last few minutes.
                // The regular public settlement anchor must also be fetched.
                // Never widen the signed orders, fills or income queries.
                if self.funding_pager.is_none() {
                    self.funding_pager = Some(FundingPager::for_reconciliation(
                        binding.contract.identity.instrument.clone(),
                        self.history_start_ms.ok_or("missing reconciliation start")?,
                        self.end_ms,
                        self.adjusted_funding_interval_ms,
                        engine.state().funding_history.as_ref(),
                    )?);
                }
                self.hashes.push(info.body_sha256());
                if matches!(queries.get(OPENING_RULES), Some((Query::Instruments, _))) {
                    let r = answered(&self.opening, OPENING_RULES)?;
                    let now = io.now_ns()?.max(engine.state().clock_ns);
                    // The reply (the whole market's rules, 1–2 MB) was
                    // parsed, checked against the binding and hashed by the
                    // worker that read it (Tokyo: done here, this step held
                    // the event thread 1.2–1.5 s). Here: the comparisons
                    // with the budget, the scheduler, the order bound and
                    // the clock, and the commit of the observation.
                    let validated: Result<()> = (|| {
                        let rules = r
                            .derived
                            .as_ref()
                            .and_then(|derived| derived.rules.as_ref())
                            .ok_or("exchangeInfo reply without its derived rules")?;
                        let limits = rules.limits.as_ref().map_err(Clone::clone)?;
                        crate::binance_request_load::validate_budget(
                            limits,
                            &engine.state().requests,
                        )?;
                        let reserve = crate::binance_request_load::standing_reserve(
                            &engine.state().config,
                            &engine.state().requests,
                            engine.state().protection_order_scope()?,
                        )?;
                        let pools = crate::binance_request_load::pools_from_limits(limits, &reserve)?;
                        let renewal = engine.state().safety.policy.renewal_interval_ms();
                        crate::binance_request_load::check(&self.policy, renewal, &pools)?;
                        // Start validity before any request in this cycle. A slow
                        // parallel response cannot extend an older rules reply.
                        let ttl_ms = self.policy.light.full_valid_ms;
                        let valid_until = self
                            .started_ns
                            .checked_add(
                                ttl_ms
                                    .checked_mul(1_000_000)
                                    .ok_or("exchangeInfo validity overflow")?,
                            )
                            .ok_or("exchangeInfo validity overflow")?;
                        if valid_until <= now {
                            return Err("exchangeInfo expired during recovery reads".into());
                        }
                        session.official_rules_at(
                            engine,
                            rules,
                            r.body_sha256(),
                            now,
                            valid_until,
                        )
                    })();
                    if let Err(reason) = validated {
                        engine.apply(Event::AuthorityUnavailable {
                            endpoint: "/fapi/v1/exchangeInfo".into(),
                            reason: reason.clone(),
                            now_ns: now,
                        })?;
                        return Err(EXCHANGE_FACTS_UNAVAILABLE.into());
                    }
                    self.hashes.push(r.body_sha256());
                }
                self.hashes.push(answered(&self.opening, OPENING_ACCOUNT_CONFIG)?.body_sha256());
                self.hashes.push(answered(&self.opening, OPENING_SYMBOL_CONFIG)?.body_sha256());
                // The history only after this open-orders snapshot is in.
                let binding = session.binding();
                let open = answered(&self.opening, OPENING_OPEN_ORDERS)?;
                self.active_orders = crate::reconcile::open_orders(binding, open)?;
                self.hashes.push(open.body_sha256());
                self.opening.clear();
                self.stage = Stage::Listing;
            }
            Stage::Listing => {
                let mut waiting = false;
                let mut refused = None;
                // Independent probes alongside history. Apply each answer
                // on arrival, but commit evidence in canonical order
                // regardless of network completion order.
                // The conditional orders, which `openOrders` does not
                // list (SYSTEM_INVARIANTS §2.2 账户事实、命令合同与资源): any open one blocks new risk.
                if !self.algo_orders_read {
                    match io.query(engine, binding, Query::OpenAlgoOrders, None) {
                        Ok(response) => {
                            let open = crate::reconcile::open_algo_orders(binding, &response.body)?;
                            self.hashes.push(response.body_sha256());
                            engine.apply(Event::AlgoOrdersObserved {
                                open,
                                now_ns: io.now_ns()?,
                                evidence_hash: response.body_sha256(),
                            })?;
                            self.algo_orders_read = true;
                        }
                        Err(reason) if reason == crate::service::READ_PENDING => waiting = true,
                        Err(reason) if crate::driver::budget_refused(&reason) => refused = Some(reason),
                        Err(reason) => return Err(reason),
                    }
                }
                // The maintenance brackets the contract margins with must be
                // the account's actual ones (§2.1: Leverage Bracket REST).
                if self.brackets_hash.is_none() && refused.is_none() {
                    match io.query(engine, binding, Query::LeverageBracket, None) {
                        Ok(response) => {
                            let actual =
                                crate::reconcile::leverage_brackets(binding, &response.body)?;
                            if !crate::reconcile::same_brackets(
                                &actual,
                                &binding.contract.maintenance,
                            ) {
                                return Err(
                                    "contract maintenance brackets differ from Binance leverageBracket: refresh the contract"
                                        .into(),
                                );
                            }
                            self.brackets_hash = Some(response.body_sha256());
                        }
                        Err(reason) if reason == crate::service::READ_PENDING => waiting = true,
                        Err(reason) if crate::driver::budget_refused(&reason) => refused = Some(reason),
                        Err(reason) => return Err(reason),
                    }
                }
                // One pager per kind at a time; each kind's shards in order.
                let plan = self.plan.as_ref().ok_or("history plan absent")?;
                for (slot, &(kind, since, before)) in plan.iter().enumerate() {
                    if self.pager_slots.contains(&slot)
                        || self.history_hashes.contains_key(&slot)
                        || self
                            .pagers
                            .iter()
                            .any(|p| kind_name(p.kind) == kind_name(kind))
                    {
                        continue;
                    }
                    // Earlier shards of this kind are done (one at a time).
                    self.pagers.push(Pager::new(
                        binding.clone(),
                        kind,
                        since,
                        before,
                    )?);
                    self.pager_slots.push(slot);
                }
                let mut index = 0;
                while index < self.pagers.len() {
                    let slot = self.pager_slots[index];
                    // Read to the end: every page is admitted through the
                    // request budget and the cycle is bounded by
                    // `maximum_cycle_ms`, never by a configured page count.
                    let pager = &mut self.pagers[index];
                    if refused.is_some() {
                        index += 1;
                        continue;
                    }
                    match io.page(engine, binding, pager) {
                        Ok(rows) => {
                            match pager.kind {
                                Kind::Orders => self.order_rows.extend(rows),
                                Kind::Fills => self.fill_rows.extend(rows),
                                Kind::Cash => self.cash_rows.extend(rows),
                            }
                            if pager.complete {
                                self.history_hashes
                                    .insert(slot, std::mem::take(&mut pager.evidence_hashes));
                                self.pagers.remove(index);
                                self.pager_slots.remove(index);
                                continue;
                            }
                            // Its next page goes at the next step.
                            waiting = true;
                        }
                        Err(reason) if reason == crate::service::READ_PENDING => waiting = true,
                        Err(reason) if crate::driver::budget_refused(&reason) => {
                            refused = Some(reason)
                        }
                        Err(reason) => return Err(reason),
                    }
                    index += 1;
                }
                if let Some(pager) = self.funding_pager.as_mut()
                    && !pager.complete
                    && refused.is_none()
                {
                    match io.funding_page(engine, binding, pager) {
                        Ok(()) => waiting |= !pager.complete,
                        Err(reason) if reason == crate::service::READ_PENDING => waiting = true,
                        Err(reason) if crate::driver::budget_refused(&reason) => refused = Some(reason),
                        Err(reason) => return Err(reason),
                    }
                }
                if let Some(reason) = refused
                    && !waiting
                {
                    return Err(reason);
                }
                let shards = self.plan.as_ref().map_or(0, VecDeque::len);
                if !self.algo_orders_read || self.brackets_hash.is_none()
                    || self.history_hashes.len() < shards
                    || self.funding_pager.as_ref().is_some_and(|pager| {
                        !pager.complete
                    })
                {
                    return Ok(());
                }
                self.hashes.push(self.brackets_hash.take().ok_or("missing verified bracket hash")?);
                for hashes in std::mem::take(&mut self.history_hashes).into_values() {
                    self.hashes.extend(hashes);
                }
                if let Some(pager) = &mut self.funding_pager {
                    if !pager.complete {
                        self.incomplete.insert("funding");
                    }
                    self.hashes.append(&mut pager.evidence_hashes);
                }
                self.orders = binance_history_facts::orders(binding, &self.order_rows)?;
                self.order_rows = Vec::new();
                self.lookups = lookup_candidates(binding, engine.state(), &self.orders, &self.active_orders)?;
                self.stage = Stage::Lookups;
            }
            Stage::Lookups => {
                // A rejected/not-found status is no evidence either way; the
                // order stays unreconciled and blocks this cycle's commit.
                if !read_wave(
                    engine,
                    binding,
                    io,
                    &self.lookups,
                    &mut self.lookup_answers,
                    false, None,
                )? {
                    return Ok(());
                }
                for (answer, (_, client_id)) in self.lookup_answers.iter().zip(&self.lookups) {
                    if let (Some(Err(reason)), Some(client_id)) = (answer, client_id)
                        && reason == crate::service::ORDER_ABSENT
                    {
                        self.absent_orders.push(binding.order_id(client_id)?);
                    }
                    let (Some(Ok(r)), Some(client_id)) = (answer, client_id) else {
                        continue;
                    };
                    let order = crate::reconcile::order_status(binding, r)?;
                    if order.client_id.as_deref() != Some(client_id.as_str()) {
                        return Err("individual lookup returned a different client id".into());
                    }
                    if self.orders.iter().any(|o| o.exchange_order_id == order.exchange_order_id) {
                        return Err("individual lookup conflicts with exchange order history".into());
                    }
                    self.hashes.push(order.evidence_hash.clone());
                    let id = binding.order_id(client_id)?;
                    if let Some(interval) = post_interval(engine.state(), id)
                        && order.terminal
                        && order.placed_ms.zip(order.updated_ms)
                            .is_some_and(|(at, end)| at <= end && end < interval.lower_ms)
                    {
                        // The old execution belongs to a different incarnation.
                        // It can neither fill nor acknowledge this Post.
                        self.historical_names.insert(id, order.evidence_hash);
                        continue;
                    }
                    self.orders.push(order);
                }
                self.lookup_answers.clear();
                self.stage = Stage::AccountAfter;
            }
            Stage::AccountAfter => {
                let done = read_wave(engine, binding, io, &CLOSING_READS,
                    &mut self.after, false, Some((session, &mut self.transport_after_reads)))?;
                self.account_after.observe(binding, &self.after)?;
                if !done {
                    return Ok(());
                }
                let mark = answered(&self.after, 2)?;
                self.hashes.push(mark.body_sha256());
                self.mark = Some(decode_mark(binding, &mark.body)?);
                self.after.clear();
                self.stage = Stage::Commit;
            }
            Stage::Commit | Stage::Done => {}
        }
        Ok(())
    }
}

fn decode_mark(binding: &Binding, body: &[u8]) -> Result<i64> {
    let v: Value = serde_json::from_slice(body).map_err(|_| "invalid mark response")?;
    if v["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
        return Err("foreign mark instrument".into());
    }
    // Binance publishes the mark with more digits than the price grid
    // ("71.16770256" on a 0.01 tick). Like the public mark stream, round
    // half-up to the nearest price atom: a mark is never an order price.
    let text = match &v["markPrice"] {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        _ => return Err("missing exact decimal".into()),
    };
    let mark = i64::try_from(mm_core::nearest_atoms(
        &text,
        binding.contract.units().price_decimals,
    )?)
    .map_err(|_| "mark price overflow")?;
    if mark <= 0 {
        return Err("invalid mark price".into());
    }
    Ok(mark)
}
/// The account health a clean cycle grants.
struct Grant<'a> {
    now: u64,
    /// End of the account health itself.
    until: u64,
    mark: i64,
    account: &'a binance_account::Observation,
    public_until: u64,
    private_until: u64,
}
fn grant_health(engine: &mut Engine, grant: Grant<'_>) -> Result<()> {
    let Grant {
        now,
        until,
        mark,
        account,
        public_until,
        private_until,
    } = grant;
    // Transport freshness is verified by the service driver.
    engine
        .state()
        .source_sequences
        .get("private/transport")
        .ok_or("private transport absent")?;
    if until <= now {
        return Err("account facts expired during recovery".into());
    }
    let version = engine
        .state()
        .sequence
        .checked_add(1)
        .ok_or("account fact version overflow")?;
    engine.apply(Event::Health(AccountHealth {
        observed_ns: now,
        valid_until_ns: until,
        mark_price: mark,
        equity: account.equity,
        free_margin: account.free_margin,
        reserved_orders: engine.state().confirmed_order_margin(account.open_order_margin),
        position_equity: account.position_equity,
        isolated_account: account.isolated_account,
        reconciled_position: account.position,
        facts_version: version,
        public_valid_until_ns: public_until,
        private_valid_until_ns: private_until,
        transport_valid_until_ns: public_until.min(private_until),
        book_epoch: engine.state().book.epoch,
        book_sequence: engine.state().book.sequence,
    }))?;
    Ok(())
}

/// Why a light refresh cannot renew account health now: a full
/// reconciliation is needed instead. `Ok` when it can.
///
/// A light refresh proves only the current state. It renews health only
/// while: light refreshes are configured; the kernel's last reconciliation
/// was a full one without issues, completed, with one cycle to spare, less
/// than `full_valid_ms` ago (`full_refresh_due` says when the next full one
/// is scheduled; a due full cycle that fails on its transport or time bound
/// does not stop light refreshes before `full_valid_ms`); no
/// halt a full reconciliation clears is latched (`reconciliation_required`,
/// `account_refresh_required`, private stream gap, loss, unanchored or
/// missing snapshot, account modes unproven, recovery not converging, and
/// the restart halts `Session::reconcile_clears` names); and the private
/// stream is ready. A private stream gap therefore never renews health by
/// a light refresh: every gap latches one of those halts until a full
/// reconciliation clears it.
/// Whether the scheduled full reconciliation is due: the last clean one
/// completed `full_refresh_ms` ago or more (or there is none).
pub fn full_refresh_due(state: &mm_core::engine::State, policy: &Policy, now_ns: u64) -> bool {
    let light = &policy.light;
    state
        .recovery
        .as_ref()
        .filter(|r| r.issues.is_empty())
        .is_none_or(|report| {
            now_ns.saturating_sub(report.completed_ns)
                >= light.full_refresh_ms.saturating_mul(1_000_000)
        })
}
pub fn refresh_refusal(
    state: &mm_core::engine::State,
    session: &Session,
    policy: &Policy,
    now_ns: u64,
) -> std::result::Result<(), String> {
    let light = &policy.light;
    if state.handback_sequence.is_some() {
        return Err("watchdog handback requires full reconciliation".into());
    }
    if state.reduce_reconciliation_required_after().is_some() {
        return Err("disputed reduction requires full reconciliation".into());
    }
    for halt in std::iter::once("reconciliation_required").chain(session.reconcile_clears()) {
        if state.halted.contains(halt) {
            return Err(format!("halt {halt} needs a full reconciliation"));
        }
    }
    let report = state
        .recovery
        .as_ref()
        .filter(|r| r.issues.is_empty())
        .ok_or("no clean full reconciliation")?;
    let ms = |v: u64| v.saturating_mul(1_000_000);
    let age = now_ns.saturating_sub(report.completed_ns);
    if now_ns < report.completed_ns {
        return Err("the last full reconciliation is not in the past".into());
    }
    if age.saturating_add(ms(policy.maximum_cycle_ms)) >= ms(light.full_valid_ms) {
        return Err("the last full reconciliation is too old for a light refresh".into());
    }
    if state.authority_faults.contains_key("/fapi/v1/exchangeInfo") {
        return Err("current exchangeInfo authority unavailable".into());
    }
    let rules = state
        .authority_sources
        .get("/fapi/v1/exchangeInfo")
        .ok_or("current exchangeInfo evidence absent")?;
    let through = now_ns
        .checked_add(ms(policy.maximum_cycle_ms))
        .ok_or("exchangeInfo freshness check overflow")?;
    if rules.valid_until_ns.is_none_or(|until| through >= until) || rules.rate_limits.is_empty() {
        return Err("exchangeInfo expires before light refresh completes".into());
    }
    if !session.private_ready() {
        return Err("private stream not ready".into());
    }
    Ok(())
}
/// End of a light refresh's account health: `health_ttl_ms` from the first
/// read (`observed_ns`),
/// but never past `full_valid_ms` after the last clean full reconciliation
/// completed (`full_completed_ns`).
pub fn light_health_until(
    observed_ns: u64,
    policy: &Policy,
    full_completed_ns: u64,
) -> Result<u64> {
    let light = &policy.light;
    let ttl = observed_ns
        .checked_add(
            policy
                .health_ttl_ms
                .checked_mul(1_000_000)
                .ok_or("health TTL overflow")?,
        )
        .ok_or("health TTL overflow")?;
    let cap = full_completed_ns
        .checked_add(
            light
                .full_valid_ms
                .checked_mul(1_000_000)
                .ok_or("full validity overflow")?,
        )
        .ok_or("full validity overflow")?;
    Ok(ttl.min(cap))
}
/// Private account cursors (kernel frame counts) of `state`: the private
/// sources that carry account, order and fill events, not the transport
/// heartbeat and not the recovery's own history.
/// A normal change invalidates these particular reads, never the need for
/// an independently verified account. A gap, a new halt, a cursor regression
/// or a change on another source cannot take this path.
fn own_activity(
    state: &mm_core::engine::State,
    before: &BTreeMap<String, u64>,
    after: &BTreeMap<String, u64>,
) -> bool {
    state.position_confirmed && state.halted.is_empty() && before != after
        && (state.ledger.missing_fees() == 0
            || after.get("private/TRADE_LITE") != before.get("private/TRADE_LITE"))
        && before.iter().all(|(key, old)| after.get(key).is_some_and(|new| new >= old))
        && after.iter().filter(|(key, n)| before.get(*key) != Some(*n)).all(|(key, _)| {
            matches!(key.as_str(), "private/ORDER_TRADE_UPDATE" | "private/TRADE_LITE" | "private/ACCOUNT_UPDATE")
        })
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshProgress {
    Pending,
    /// Account reads straddled a booked fill. No permission was renewed;
    /// a fresh light cycle may run at its usual bounded cadence.
    Retry,
    /// The current state agrees with the kernel; health was renewed (when
    /// a strategy permit was given).
    Renewed,
    /// A full reconciliation is needed. When the refresh found a
    /// difference with the kernel (or account activity during its reads)
    /// it latched `account_refresh_required` first, so no new risk follows
    /// before the full reconciliation.
    Escalate(String),
}
#[derive(Clone, Copy)]
enum RefreshStage {
    /// Together: account, positions, ordinary/algo orders, mark and modes.
    Reads,
    Commit,
    Done,
}
/// One light refresh: the current-state reads only (account, positions,
/// ordinary/algo orders, mark, account/symbol configuration and Binance
/// quantitative-trading status;
/// `Work::Light`), compared with the kernel. No history, fees,
/// funding or exchange rules are read, and
/// nothing is applied to the kernel but the renewed health or the latch.
/// The invariants: a difference latches `account_refresh_required` and
/// escalates. A single matched ORDER confirmation can join a read wave
/// after a new private fence. Other own activity invalidates the reads. Other cursor
/// changes escalate. A stable wave waits for a private frame
/// after the reads, as a full cycle does; nothing is renewed while a full
/// reconciliation is needed (`refresh_refusal`); and the renewed health
/// ends no later than `full_valid_ms` after the last full reconciliation
/// (`light_health_until`).
pub struct Refresh {
    policy: Policy,
    stage: RefreshStage,
    started_ns: u64,
    account: AccountPair,
    active_orders: Vec<crate::private::Order>,
    hashes: Vec<String>,
    mark: Option<i64>,
    cursors_before: Option<BTreeMap<String, u64>>,
    transport_after_reads: Option<u64>,
    delta_joined: bool,
    answers: Answers,
}
impl Refresh {
    pub(crate) fn new(policy: Policy, started_ns: u64) -> Self {
        Self {
            policy,
            stage: RefreshStage::Reads,
            started_ns,
            account: AccountPair::default(),
            active_orders: vec![],
            hashes: vec![],
            mark: None,
            cursors_before: None,
            transport_after_reads: None,
            delta_joined: false,
            answers: vec![],
        }
    }
    fn escalate(engine: &mut Engine, reason: String) -> Result<RefreshProgress> {
        engine.apply(Event::Trip {
            reason: "account_refresh_required".into(),
        })?;
        Ok(RefreshProgress::Escalate(reason))
    }
    // Validate the completed wave before requesting a transport fence,
    // then recheck on every commit attempt while waiting for that fence.
    fn read_conflict(
        &mut self,
        engine: &mut Engine,
        session: &Session,
        now: u64,
    ) -> Result<Option<RefreshProgress>> {
        // A halt latched during the reads (a private gap, an
        // account event) needs the full reconciliation it names.
        if let Err(reason) = refresh_refusal(engine.state(), session, &self.policy, now) {
            self.stage = RefreshStage::Done;
            return Ok(Some(RefreshProgress::Escalate(reason)));
        }
        let before = self
            .cursors_before
            .as_ref()
            .ok_or("pre-read cursors absent")?;
        let after = account_cursors(engine.state());
        if after != *before {
            // A delayed balance report can corroborate the already
            // booked fill. Never cross a second account change or a
            // fill/order cursor. Fresh reads still supply all margins.
            let key = "private/ACCOUNT_UPDATE";
            let state = engine.state();
            if !self.delta_joined && state.health.is_none() && state.halted.is_empty()
                && !session.account_update_pending()
                && let Some(n) = before.get(key).copied().unwrap_or(0).checked_add(1)
                && after.get(key) == Some(&n)
                && before.iter().all(|(k,v)| k == key || after.get(k) == Some(v))
                && after.keys().all(|k| k == key || before.contains_key(k))
                && let Some(packet) = session.paired_delta(state,n)
                && let Some(account) = self.account.observed.as_ref()
                && binance_account::matches_observation(session.binding(), state, packet, account).is_ok_and(|v| v)
                && let Some((_,hash)) = state.source_sequences.get(key)
            {
                self.hashes.push(hash.clone());
                self.delta_joined = true;
                self.cursors_before = Some(after);
                if matches!(self.stage,RefreshStage::Commit) {
                    self.transport_after_reads = Some(request_private_cut(engine,session));
                    return Ok(Some(RefreshProgress::Pending));
                }
                return Ok(None);
            }
            self.stage = RefreshStage::Done;
            let state = engine.state();
            // Own order and fill reports during the reads are a
            // quoting account's normal activity, with or without a
            // current health grant: nothing is renewed from these
            // reads and the next refresh reads again.
            // TRADE_LITE can precede its fee-bearing report. These
            // reads already straddle a private change and grant
            // nothing. A stable retry still must reconcile all fees.
            if own_activity(state, before, &after) {
                return Ok(Some(RefreshProgress::Retry));
            }
            return Self::escalate(
                engine,
                "private account event during the light refresh".into(),
            ).map(Some);
        }
        Ok(None)
    }
    /// One step: the reads of the current wave are sent or collected.
    pub(crate) fn step(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        io: &mut crate::driver::RecoveryTransport<'_>,
    ) -> Result<RefreshProgress> {
        let result = self.step_reads(engine, session, io);
        // In-flight or budget waits keep the old bounded expiry, and so does
        // a read that failed to arrive (transport, rejection, lost worker):
        // a missing read says nothing about the account, the next light
        // refresh retries it, and the grant still lapses on its own expiry.
        // Anything else invalidates the grant and requires full recovery.
        // The account and position reads are two snapshots (ws-fapi or REST, `RecoveryTransport::account_read`) taken a few
        // milliseconds apart: a fill booked between them makes them
        // disagree. Nothing is wrong with the account and nothing was
        // renewed; fresh reads are taken at the usual cadence. A quoting
        // account fills all the time: tripping here cancelled both quotes
        // and forced a full reconciliation on a fill (Tokyo 01:51 UTC).
        if result.as_ref().is_err_and(|e| e == binance_account::SNAPSHOT_CHANGED) {
            self.stage = RefreshStage::Done;
            return Ok(RefreshProgress::Retry);
        }
        if let Err(reason) = &result
            && reason != crate::service::READ_PENDING
            && !crate::driver::budget_refused(reason)
            && !crate::driver::recovery_cycle_failed(reason)
        {
            eprintln!("account refresh required: read step failed: {reason}");
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        if result.as_ref().is_err_and(|e| e == "account facts expired during recovery") {
            self.stage = RefreshStage::Done;
            return Self::escalate(engine, result.unwrap_err());
        }
        result
    }
    fn step_reads(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        io: &mut crate::driver::RecoveryTransport<'_>,
    ) -> Result<RefreshProgress> {
        let now = io.now_ns()?;
        // Past the bound the step still collects (`Policy::cycle_expired`).
        let expired = self.policy.cycle_expired(self.started_ns, now)?;
        // Still waiting for evidence: `Pending` within the declared bound,
        // given up past it.
        let wait = |progress: RefreshProgress| -> Result<RefreshProgress> {
            if expired && progress == RefreshProgress::Pending {
                return Err(CYCLE_EXPIRED.into());
            }
            Ok(progress)
        };
        let binding = session.binding();
        match self.stage {
            RefreshStage::Reads => {
                if self.cursors_before.is_none() {
                    if let Err(reason) = refresh_refusal(engine.state(), session, &self.policy, now)
                    {
                        self.stage = RefreshStage::Done;
                        return Ok(RefreshProgress::Escalate(reason));
                    }
                    self.cursors_before = Some(account_cursors(engine.state()));
                }
                let queries = [
                    (Query::Account, None),
                    (Query::Positions, None),
                    (Query::OpenOrders, None),
                    (Query::Mark, None),
                    // Conditional orders live in the Algo Service: `openOrders`
                    // does not list them (SYSTEM_INVARIANTS §2.2 账户事实、命令合同与资源).
                    (Query::OpenAlgoOrders, None),
                    // Flat positions do not prove isolated mode or disabled
                    // auto-add margin: re-read these facts on every grant.
                    (Query::AccountConfig, None),
                    (Query::SymbolConfig, None),
                    (Query::ApiTradingStatus, None),
                ];
                io.collect_only(expired);
                let wave = read_wave(engine, binding, io, &queries, &mut self.answers, true, None);
                io.collect_only(false);
                // A transient account/position mismatch or another failed
                // query must not mask a mode change or trading lock.
                if let Some(reason) = self.answers.iter().flatten().find_map(|a| a.as_ref().err()) {
                    self.stage = RefreshStage::Done;
                    return Self::escalate(engine, reason.clone());
                }
                let done = wave?;
                self.account.observe(binding, &self.answers)?;
                if !done {
                    return wait(RefreshProgress::Pending);
                }
                self.hashes.push(answered(&self.answers, 5)?.body_sha256());
                self.hashes.push(answered(&self.answers, 6)?.body_sha256());
                let response = answered(&self.answers, 2)?;
                self.active_orders = crate::reconcile::open_orders(binding, response)?;
                self.hashes.push(response.body_sha256());
                let r = answered(&self.answers, 3)?;
                self.hashes.push(r.body_sha256());
                self.mark = Some(decode_mark(binding, &r.body)?);
                let r = answered(&self.answers, 4)?;
                let open = crate::reconcile::open_algo_orders(binding, &r.body)?;
                self.hashes.push(r.body_sha256());
                engine.apply(Event::AlgoOrdersObserved {
                    open,
                    now_ns: now,
                    evidence_hash: r.body_sha256(),
                })?;
                self.answers.clear();
                if let Some(progress) = self.read_conflict(engine, session, now)? {
                    return wait(progress);
                }
                self.transport_after_reads = Some(request_private_cut(engine, session));
                self.stage = RefreshStage::Commit;
            }
            RefreshStage::Commit => {
                if !session.private_ready() {
                    return wait(RefreshProgress::Pending);
                }
                if let Some(progress) = self.read_conflict(engine, session, now)? {
                    return wait(progress);
                }
                if session.account_update_pending() {
                    self.stage = RefreshStage::Done;
                    return Ok(RefreshProgress::Retry);
                }
                let before = self.cursors_before.as_ref().ok_or("pre-read cursors absent")?;
                let transport_after = self
                    .transport_after_reads
                    .ok_or("post-read transport cursor absent")?;
                let watermarks = overlap_watermarks(before, transport_after)?;
                if engine
                    .state()
                    .source_sequences
                    .get("private/transport")
                    .is_none_or(|(n, _)| *n < watermarks["private/transport"])
                {
                    return wait(RefreshProgress::Pending);
                }
                let ttl = self
                    .policy
                    .health_ttl_ms
                    .checked_mul(1_000_000)
                    .ok_or("transport TTL overflow")?;
                let Some((public_until, private_until)) = session.transport_deadlines(ttl) else {
                    return wait(RefreshProgress::Pending);
                };
                if now >= public_until || now >= private_until {
                    return wait(RefreshProgress::Pending);
                }
                let observed = self.account.observed.as_ref().ok_or("account absent")?;
                self.stage = RefreshStage::Done;
                // Require the same booking and cash lineage at commit. A
                // delta may have preceded the reads or joined in flight.
                // Neither ordering releases frozen margin before comparison.
                let delta = before.get("private/ACCOUNT_UPDATE")
                    .and_then(|&n| session.paired_delta(engine.state(),n));
                if self.delta_joined && delta.is_none() {
                    return Ok(RefreshProgress::Retry);
                }
                if let Some(packet) = delta {
                    if !binance_account::matches_observation(binding,engine.state(),packet,observed)? {
                        return Self::escalate(engine,"private funds differ from account cut".into());
                    }
                    if !self.delta_joined {
                        let (_,hash) = engine.state().source_sequences.get("private/ACCOUNT_UPDATE")
                            .ok_or("missing corroborated private cursor")?;
                        self.hashes.push(hash.clone());
                    }
                }
                // snapshot checks namespace, ownership and duplicate IDs once.
                // Retain the source hashes for the independent grant digest below.
                let mut hashes = self.hashes.clone();
                hashes.extend(observed.evidence_hashes.iter().cloned());
                // A comparison only: the snapshot is never applied, so it
                // claims no history coverage in the WAL. The completeness
                // flags are set so that only state differences are reported.
                let snapshot = crate::reconcile::snapshot(
                    binding,
                    engine.state(),
                    Coverage {
                        started_ns: self.started_ns,
                        completed_ns: now,
                        private_watermarks: watermarks,
                        fills_complete: true,
                        fill_history_ms: None,
                        cash_complete: true,
                        cash_history: None,
                        orders_complete: true,
                        equivalent_cash: observed.equivalent_cash,
                        equivalent_cash_tolerance: observed.equivalent_cash_tolerance,
                        position: observed.position,
                        evidence_hashes: hashes,
                    },
                    &self.active_orders,
                );
                let (snapshot_hash, issues) =
                    match snapshot.and_then(|s| mm_core::recovery::reconcile(engine.state(), &s)) {
                        Ok(report) => (Some(report.snapshot_hash), report.issues),
                        Err(reason) => (None, vec![reason]),
                    };
                if !issues.is_empty() {
                    return Self::escalate(
                        engine,
                        format!(
                            "light refresh differs from the kernel: {}",
                            issues.join(", ")
                        ),
                    );
                }
                let full = engine
                    .state()
                    .recovery
                    .as_ref()
                    .ok_or("no full reconciliation")?
                    .completed_ns;
                let until = light_health_until(self.started_ns, &self.policy, full)?;
                if until <= now {
                    return Self::escalate(
                        engine,
                        "account facts expired during recovery".into(),
                    );
                }
                // Bind the grant to the current mode/account/position
                // evidence, read interval and full recovery identity.
                // Raw responses remain in the existing REST evidence WAL;
                // this metadata frame is not a second account snapshot.
                let source = "recovery/account_refresh";
                let sequence = engine
                    .state()
                    .source_sequences
                    .get(source)
                    .map_or(Ok(1), |(n, _)| {
                        n.checked_add(1).ok_or("account refresh sequence overflow")
                    })?;
                let evidence_hash = mm_core::joint::controller::fingerprint(&(
                    snapshot_hash,
                    &self.hashes,
                    &observed.evidence_hashes,
                    self.started_ns,
                    now,
                    until,
                    full,
                ))?;
                engine.apply(Event::EvidenceFrame(std::sync::Arc::new(mm_core::input::Frame {
                    epoch: 1,
                    run_id: binding.deployment.clone(),
                    identity: binding.contract.identity.clone(),
                    source: source.into(),
                    sequence,
                    receive_ns: now,
                    wall_time_ns: 0,
                    exchange_time_ns: None,
                    evidence_hash,
                    facts: vec![],
                })))?;
                grant_health(
                    engine,
                    Grant {
                        now,
                        until,
                        mark: self.mark.ok_or("mark absent")?,
                        account: observed,
                        public_until,
                        private_until,
                    },
                )?;
                // Every included cursor is fenced. Funds, position and
                // order liabilities passed the same reconciliation.
                session.account_reconciled();
                return Ok(RefreshProgress::Renewed);
            }
            RefreshStage::Done => {
                return Err("light refresh already finished".into());
            }
        }
        Ok(RefreshProgress::Pending)
    }
}

/// Orders the venue closed on its own initiative (a deadman countdown, a
/// liquidation or administrative cancel, an expiry) while no command of the
/// kernel was pending: their final record in this cycle's history or
/// individual status (`orders`, already merged with the active snapshot,
/// whose live row takes precedence) closes them in the kernel
/// (`Event::OrderClosed`). Only when the record agrees with the kernel's
/// side, total and executions; an order the record does not match, or that
/// is merely absent from the active snapshot, stays as it is and the
/// reconciliation reports it.
fn close_venue_terminated(
    binding: &Binding,
    engine: &mut Engine,
    orders: &[crate::private::Order],
) -> Result<()> {
    let mut closes = Vec::new();
    for (id, managed) in engine.state().active_orders() {
        if managed.order.pending != mm_core::orders::Pending::None {
            continue;
        }
        let client_id = binding.client_id(*id)?;
        let mut records = orders
            .iter()
            .filter(|o| o.client_id.as_deref() == Some(client_id.as_str()));
        let (Some(record), None) = (records.next(), records.next()) else {
            continue;
        };
        if record.terminal
            && record.price == Some(engine.state().venue_order_price(*id)?)
            && record.side == managed.order.side
            && record.total == managed.order.total
            && record.filled == managed.order.filled
        {
            closes.push(Event::OrderClosed {
                order_id: *id,
                generation: managed.generation,
                total: record.total,
                filled: record.filled,
                evidence: record.evidence_hash.clone(),
            });
        }
    }
    for close in closes {
        engine.apply(close)?;
    }
    Ok(())
}

// Only the reservation bound to this exact Attempt supplies exchange
// time. Local receipt nanoseconds are not exchange timestamps.
fn post_interval(state: &mm_core::engine::State, id: u64) -> Option<mm_core::request_budget::TimeRange> {
    let (command, intent) = state.outstanding_attempts().find(|(_, i)|
        matches!(&i.command.action, mm_core::joint::control::Action::Post { key, .. } if key.id == id))?;
    let reservation = state.requests.budget.reservations.get(&format!("core/{command}"))?;
    (intent.request_serial == Some(reservation.serial)).then_some(reservation.interval)
}

/// Refusals for the placements of `order_id` that were never placed.
///
/// A Post is recorded as attempted before its request is handed to the
/// socket. A process that dies in between leaves the command Unknown and
/// the order known only locally: no venue order, no history row, no private
/// report. Absence alone proves nothing while the request could still
/// arrive. Binance accepts a signed request only while
/// `serverTime - timestamp <= recvWindow` and `timestamp < serverTime + 1000`
/// (`rest::BINANCE_RECV_WINDOW_MS`, `rest::BINANCE_AHEAD_MS`), and the
/// timestamp is taken no later than the attempt. A lookup made later than
/// the attempt by more than both bounds therefore reads the venue after the
/// last instant it could have accepted the request, and "no such order"
/// then means the order was never created (Tokyo 2026-12-17 02:40 UTC: a
/// Post attempted but not written kept every reconciliation unresolved).
///
/// Only an Unknown Post of an order without any booked fill qualifies: an
/// Attempted command may still have a live writer in this process. Binance
/// removes an unfilled cancelled or expired order only days after its
/// creation, far outside the window in which a command stays unresolved.
fn unplaced_after_window(state: &mm_core::engine::State, order_id: u64, lookup_started_ns: u64) -> Vec<mm_core::engine::Receipt> {
    use mm_core::engine::CommandStatus;
    use mm_core::joint::control::Action;
    let window_ns = (crate::rest::BINANCE_RECV_WINDOW_MS + crate::rest::BINANCE_AHEAD_MS.unsigned_abs())
        .saturating_mul(1_000_000);
    let unfilled = state.orders.get(&order_id).is_some_and(|managed| managed.order.filled == 0
        && matches!(managed.order.pending, mm_core::orders::Pending::Place | mm_core::orders::Pending::UnknownPlace));
    if !unfilled { return Vec::new(); }
    state.outstanding_attempts()
        .filter(|(_, intent)| intent.status == CommandStatus::Unknown
            && matches!(&intent.command.action, Action::Post { key, .. } if key.id == order_id)
            && intent.attempted_ns.is_some_and(|attempted|
                attempted.checked_add(window_ns).is_some_and(|closed| closed < lookup_started_ns)))
        .map(|(id, _)| crate::execution::refusal(id,
            "not-sent:no such order at the venue after the request's acceptance window".into(), None))
        .collect()
}

/// Retained history does not enumerate every currently active order. Merge the
/// independently queried live snapshot and keep contradictions blocked instead
/// of treating absence as cancel. A terminal history order (e.g. a rejected
/// placement) that shares a client id with a different live order would let
/// recovery confirm the wrong one, so that is a contradiction too.
///
/// The live snapshot is read before the history and the individual lookups.
/// The same order live in it and terminal in a later read (cancelled,
/// filled or expired between the two reads) is the account changing during
/// the cycle, not a contradiction: `None`, and the cycle commits nothing.
fn merge_active(
    mut orders: Vec<crate::private::Order>,
    active: &[crate::private::Order],
) -> Result<Option<Vec<crate::private::Order>>> {
    // The open-orders read preceded history. A later live record that
    // was absent from that read is the opposite race to a later terminal.
    // Neither direction establishes a coherent cut.
    let active_ids: BTreeSet<_> = active.iter().map(|o| o.exchange_order_id.as_str()).collect();
    if orders.iter().any(|o| !o.terminal && !active_ids.contains(o.exchange_order_id.as_str())) {
        return Ok(None);
    }
    for active in active {
        if orders.iter().any(|o| {
            o.terminal
                && o.client_id.is_some()
                && o.client_id == active.client_id
                && o.exchange_order_id != active.exchange_order_id
        }) {
            return Err("active order shares client id with terminal history".into());
        }
        if let Some(old) = orders
            .iter_mut()
            .find(|o| o.exchange_order_id == active.exchange_order_id)
        {
            if old.terminal {
                return Ok(None);
            }
            if old.client_id != active.client_id || old.side != active.side {
                return Err("active order identity conflicts with order history".into());
            }
            if old.total != active.total || old.price != active.price || old.filled != active.filled {
                return Ok(None);
            }
            *old = active.clone();
        } else {
            orders.push(active.clone());
        }
    }
    Ok(Some(orders))
}


/// Binance history is filtered by order creation time, so a managed order
/// created before the window is absent from it. Query such orders one by one
/// when the core still needs their state: bounded by live/pending orders.
fn lookup_candidates(
    binding: &Binding,
    state: &mm_core::engine::State,
    window: &[crate::private::Order],
    active: &[crate::private::Order],
) -> Result<Vec<(Query, Option<String>)>> {
    let seen: BTreeSet<_> = window
        .iter()
        .chain(active)
        .filter_map(|o| o.client_id.as_deref())
        .collect();
    let mut out = Vec::new();
    let mut ids: Vec<_> = state.recovery_order_ids().collect();
    ids.sort_unstable();
    for id in ids {
        let client_id = binding.client_id(id)?;
        if !seen.contains(client_id.as_str()) {
            out.push((Query::Order, Some(client_id)));
        }
    }
    Ok(out)
}

/// ACCOUNT_CONFIG_UPDATE frames the kernel has applied (their source's
/// sequence; 0 before the first).
fn config_updates(state: &mm_core::engine::State) -> u64 {
    state
        .source_sequences
        .get(crate::session::ACCOUNT_CONFIG_SOURCE)
        .map_or(0, |s| s.0)
}
/// Binance trade history names only the exchange order id. Resolve it through
/// the canonical managed-order identity already recorded with the trade.
fn attribute_known_trades(
    binding: &Binding,
    state: &mm_core::engine::State,
    fills: &mut [crate::private::Fill],
) -> Result<()> {
    for fill in fills.iter_mut().filter(|fill| fill.client_id.is_none()) {
        let (trade, _) = crate::private::trade_identity(binding, &fill.symbol, &fill.external_id)?;
        let Some(booked) = state.ledger.lookup_trade(trade)? else { continue };
        let native_id = crate::private::native_trade_id(&fill.external_id)?;
        if booked.native_trade_id.is_some_and(|id| id != native_id) {
            return Err("conflicting native trade identity in history".into());
        }
        // Leave history without a matching exchange order unattributed.
        let Some(id) = booked.managed_order_id else { continue };
        if state.orders.get(&id).is_some_and(|order| order.order.has_trade(trade)) {
            fill.client_id = Some(binding.client_id(id)?);
        }
    }
    Ok(())
}

/// Request a pong after the account reads and keep the preceding stream cursor.
fn request_private_cut(engine: &Engine, session: &Session) -> u64 {
    let cursor = engine.state().source_sequences.get("private/transport").map_or(0, |(n, _)| *n);
    session.request_private_ping();
    cursor
}


#[cfg(test)]
mod startup_tests {
    use super::*;

    #[test]
    fn rule_refresh_preserves_opening_query_indices() {
        for rules in [false, true] {
            let queries = opening_queries(rules);
            assert!(queries.len()<=crate::driver::RECOVERY_READS_IN_FLIGHT);
            assert_eq!(matches!(queries.get(OPENING_RULES), Some((Query::Instruments, _))), rules);
            assert!(matches!(queries[0].0, Query::Account));
            assert!(matches!(queries[1].0, Query::Positions));
            assert!(matches!(queries[OPENING_OPEN_ORDERS].0, Query::OpenOrders));
            assert!(matches!(queries[OPENING_ACCOUNT_CONFIG].0, Query::AccountConfig));
            assert!(matches!(queries[OPENING_SYMBOL_CONFIG].0, Query::SymbolConfig));
            assert!(matches!(queries[OPENING_FUNDING_INFO].0, Query::FundingInfo));
        }
    }

    #[test]
    fn retired_rate_timer_is_not_a_configuration_option() {
        assert!(serde_json::from_str::<LightPolicy>(r#"{"full_valid_ms":300000}"#).is_ok());
        assert!(serde_json::from_str::<LightPolicy>(
            r#"{"full_valid_ms":300000,"commission_refresh_ms":300000}"#
        ).is_err());
    }
}
