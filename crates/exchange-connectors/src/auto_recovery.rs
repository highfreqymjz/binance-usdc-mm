//! Automatic bounded account/history recovery. No state is unlocked until the
//! independent account valuation, history since the last reconciled watermark
//! and private overlap agree. Each cycle reads only from that durable watermark
//! (minus an overlap) so its cost does not grow with runtime.
use crate::{
    Result, Venue, account,
    execution::Binding,
    history::{Kind, Pager},
    history_facts,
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
pub const CHECKPOINT_SOURCE: &str = "recovery/history";
/// Re-read this much history before the watermark: covers venue publication
/// delay and local/exchange clock skew. Re-read rows are idempotent in core.
pub const OVERLAP_MS: u64 = 5 * 60_000;

/// Reconciled watermark from committed core state, if any.
pub fn checkpoint(state: &mm_core::engine::State) -> Option<u64> {
    state
        .source_sequences
        .get(CHECKPOINT_SOURCE)
        .map(|(ms, _)| *ms)
}

/// First history time this cycle must read. Fails with an explicit retention
/// gap instead of reading a range the venue no longer serves.
pub fn history_since(
    venue: Venue,
    policy: &Policy,
    state: &mm_core::engine::State,
    end_ms: u64,
) -> Result<u64> {
    let since = checkpoint(state).map_or(policy.inception_ms, |through| {
        through.saturating_sub(OVERLAP_MS).max(policy.inception_ms)
    });
    if since >= end_ms {
        return Err("recovery boundary does not follow reconciled watermark".into());
    }
    let floor = crate::history::retention_floor(venue, end_ms).max(policy.retained_since_ms);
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
    pub retained_since_ms: u64,
    pub maximum_pages: usize,
    pub refresh_ms: u64,
    pub health_ttl_ms: u64,
    pub maximum_cycle_ms: u64,
}
impl Policy {
    pub fn validate(&self) -> Result<()> {
        if self.inception_ms < self.retained_since_ms
            || self.maximum_pages == 0
            || self.refresh_ms == 0
            || self.health_ttl_ms <= self.refresh_ms
            || self.maximum_cycle_ms == 0
        {
            return Err("invalid recovery coverage/freshness policy".into());
        }
        Ok(())
    }
}
/// The fewest `query` requests one recovery cycle sends (`Recovery::step`):
/// instruments, account and positions before and after, open orders, at
/// least one history page each of orders, fills and cash, and the mark;
/// Binance adds the account and symbol configuration, and the commission
/// rate when a fee schedule is bound. Order lookups and further history
/// pages come on top.
pub fn minimum_queries_per_cycle(binding: &Binding) -> u64 {
    let common = 10;
    if binding.venue == Venue::Binance {
        common + 2 + u64::from(binding.contract.fee_schedule.is_some())
    } else {
        common
    }
}
pub trait Io {
    fn query(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        query: Query,
        client_id: Option<&str>,
    ) -> Result<Response>;
    fn page(
        &mut self,
        engine: &mut Engine,
        binding: &Binding,
        pager: &mut Pager,
    ) -> Result<Vec<Value>>;
    fn now_ns(&mut self) -> Result<u64>;
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    Pending,
    Recovered,
    AccountChanged,
}
#[derive(Clone, Copy)]
enum Stage {
    Instrument,
    /// Binance only: account permission and modes, then the symbol's margin
    /// type, before any balance is read.
    AccountConfig,
    SymbolConfig,
    /// Binance with a bound fee schedule: the account's actual commission.
    Commission,
    AccountBefore,
    PositionsBefore,
    ActiveOrders,
    History,
    Lookups,
    AccountAfter,
    PositionsAfter,
    Mark,
    Commit,
    Done,
}
pub struct Recovery {
    policy: Policy,
    stage: Stage,
    started_ns: u64,
    end_ms: u64,
    account_config: Option<Response>,
    account_before: Option<Response>,
    positions_before: Option<Response>,
    active_orders: Vec<crate::private::Order>,
    account_after: Option<Response>,
    positions_after: Option<Response>,
    /// Remaining (kind, since, before) shards; `None` until planned.
    plan: Option<VecDeque<(Kind, u64, u64)>>,
    pager: Option<Pager>,
    /// Client ids still to query individually (Binance pre-window orders).
    lookups: Option<Vec<String>>,
    lookup_orders: Vec<crate::private::Order>,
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
}
/// Private source cursors (kernel frame counts) of `state`, excluding the
/// recovery's own history source.
fn private_cursors(state: &mm_core::engine::State) -> BTreeMap<String, u64> {
    state
        .source_sequences
        .iter()
        .filter(|(s, _)| s.starts_with("private/") && s.as_str() != "private/history")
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
impl Recovery {
    pub fn new(binding: Binding, policy: Policy, started_ns: u64, end_ms: u64) -> Result<Self> {
        policy.validate()?;
        if end_ms <= policy.inception_ms {
            return Err("recovery boundary is not after inception".into());
        }
        binding.validate()?;
        Ok(Self {
            policy,
            stage: Stage::Instrument,
            started_ns,
            end_ms,
            account_config: None,
            account_before: None,
            positions_before: None,
            active_orders: vec![],
            account_after: None,
            positions_after: None,
            plan: None,
            pager: None,
            lookups: None,
            lookup_orders: vec![],
            order_rows: vec![],
            fill_rows: vec![],
            cash_rows: vec![],
            hashes: vec![],
            mark: None,
            config_updates_at_proof: None,
            watermarks_before: None,
            transport_after_reads: None,
            incomplete: BTreeSet::new(),
        })
    }
    pub fn step(
        &mut self,
        engine: &mut Engine,
        session: &mut Session,
        io: &mut impl Io,
        strategy_valid_until_ns: Option<u64>,
    ) -> Result<Progress> {
        let now = io.now_ns()?;
        if now < self.started_ns
            || now - self.started_ns
                > self
                    .policy
                    .maximum_cycle_ms
                    .checked_mul(1_000_000)
                    .ok_or("recovery deadline overflow")?
        {
            return Err("recovery cycle exceeded declared time bound".into());
        }
        let binding = &session.binding.clone();
        match self.stage {
            Stage::Instrument => {
                if self.plan.is_none() {
                    let since =
                        history_since(binding.venue, &self.policy, engine.state(), self.end_ms)?;
                    let mut plan = VecDeque::new();
                    for kind in [Kind::Orders, Kind::Fills, Kind::Cash] {
                        for (a, b) in crate::history::windows(binding.venue, since, self.end_ms)? {
                            plan.push_back((kind, a, b));
                        }
                    }
                    self.plan = Some(plan);
                }
                let r = io.query(engine, binding, Query::Instruments, None)?;
                crate::instrument::validate_orders(
                    binding,
                    &r.body,
                    engine.state().config.maximum_orders,
                )?;
                self.hashes.push(crate::hash(&r.body));
                self.stage = if binding.venue == Venue::Binance {
                    Stage::AccountConfig
                } else {
                    Stage::AccountBefore
                };
            }
            Stage::AccountConfig => {
                self.config_updates_at_proof = Some(config_updates(engine.state()));
                self.account_config =
                    Some(io.query(engine, binding, Query::AccountConfig, None)?);
                self.stage = Stage::SymbolConfig;
            }
            Stage::SymbolConfig => {
                let symbol = io.query(engine, binding, Query::SymbolConfig, None)?;
                let account = self
                    .account_config
                    .as_ref()
                    .ok_or("account config absent")?;
                self.hashes.extend(crate::account::binance_mode(
                    binding,
                    &account.body,
                    &symbol.body,
                )?);
                // Without a schedule the fee gate already withholds quotes.
                self.stage = if binding.contract.fee_schedule.is_some() {
                    Stage::Commission
                } else {
                    Stage::AccountBefore
                };
            }
            Stage::Commission => {
                let r = io.query(engine, binding, Query::Commission, None)?;
                let schedule = binding
                    .contract
                    .fee_schedule
                    .as_ref()
                    .ok_or("fee schedule absent")?;
                crate::fees::check_schedule(
                    schedule,
                    crate::fees::binance_commission(binding, &r.body)?,
                )?;
                self.hashes.push(crate::hash(&r.body));
                self.stage = Stage::AccountBefore;
            }
            Stage::AccountBefore => {
                if self.watermarks_before.is_none() {
                    self.watermarks_before = Some(private_cursors(engine.state()));
                }
                self.account_before = Some(io.query(engine, binding, Query::Account, None)?);
                self.stage = Stage::PositionsBefore;
            }
            Stage::PositionsBefore => {
                self.positions_before = Some(io.query(engine, binding, Query::Positions, None)?);
                self.stage = Stage::ActiveOrders;
            }
            Stage::ActiveOrders => {
                let response = io.query(engine, binding, Query::OpenOrders, None)?;
                self.active_orders = crate::reconcile::open_orders(binding, &response.body)?;
                self.hashes.push(crate::hash(&response.body));
                self.stage = Stage::History;
            }
            Stage::History => {
                if self.pager.is_none() {
                    let plan = self.plan.as_mut().ok_or("history plan absent")?;
                    let Some((kind, since, before)) = plan.pop_front() else {
                        self.stage = Stage::Lookups;
                        return Ok(Progress::Pending);
                    };
                    self.pager = Some(Pager::new(
                        binding.clone(),
                        kind,
                        since,
                        before,
                        self.policy.maximum_pages,
                    )?);
                }
                let pager = self.pager.as_mut().ok_or("history pager absent")?;
                if !pager.complete && pager.pages >= pager.maximum_pages {
                    // Read to the page budget, not to the end: the kernel is
                    // told this kind is not complete and does not reconcile.
                    self.incomplete.insert(kind_name(pager.kind));
                    self.pager = None;
                    return Ok(Progress::Pending);
                }
                let rows = io.page(engine, binding, pager)?;
                match pager.kind {
                    Kind::Orders => self.order_rows.extend(rows),
                    Kind::Fills => self.fill_rows.extend(rows),
                    Kind::Cash => self.cash_rows.extend(rows),
                }
                if pager.complete {
                    self.hashes.extend(pager.evidence_hashes.clone());
                    self.pager = None;
                }
            }
            Stage::Lookups => {
                if self.lookups.is_none() {
                    self.lookups = Some(lookup_candidates(
                        binding,
                        engine.state(),
                        &history_facts::orders(binding, &self.order_rows)?,
                        &self.active_orders,
                    )?);
                }
                let lookups = self.lookups.as_mut().ok_or("lookups absent")?;
                let Some(client_id) = lookups.last().cloned() else {
                    self.stage = Stage::AccountAfter;
                    return Ok(Progress::Pending);
                };
                match io.query(engine, binding, Query::Order, Some(&client_id)) {
                    Ok(r) => {
                        for order in crate::reconcile::order_status(binding, &r.body)? {
                            if order.client_id.as_deref() == Some(client_id.as_str()) {
                                self.hashes.push(order.evidence_hash.clone());
                                self.lookup_orders.push(order);
                            }
                        }
                    }
                    // A rejected/not-found status is no evidence either way; the
                    // order stays unreconciled and blocks this cycle's commit.
                    Err(reason) if reason == LOOKUP_REJECTED => {}
                    Err(reason) => return Err(reason),
                }
                lookups.pop();
            }
            Stage::AccountAfter => {
                self.account_after = Some(io.query(engine, binding, Query::Account, None)?);
                self.stage = Stage::PositionsAfter;
            }
            Stage::PositionsAfter => {
                self.positions_after = Some(io.query(engine, binding, Query::Positions, None)?);
                self.transport_after_reads = Some(
                    engine
                        .state()
                        .source_sequences
                        .get("private/transport")
                        .map_or(0, |(n, _)| *n),
                );
                self.stage = Stage::Mark;
            }
            Stage::Mark => {
                let r = io.query(engine, binding, Query::Mark, None)?;
                self.hashes.push(crate::hash(&r.body));
                let v: Value =
                    serde_json::from_slice(&r.body).map_err(|_| "invalid mark response")?;
                let value = if binding.venue == Venue::Kraken {
                    let mut it = v["tickers"]
                        .as_array()
                        .ok_or("missing tickers")?
                        .iter()
                        .filter(|t| {
                            t["symbol"].as_str() == Some(&binding.contract.identity.instrument)
                        });
                    let t = it.next().ok_or("mark instrument missing")?;
                    if it.next().is_some() {
                        return Err("duplicate mark instrument".into());
                    }
                    &t["markPrice"]
                } else {
                    if v["symbol"].as_str() != Some(&binding.contract.identity.instrument) {
                        return Err("foreign mark instrument".into());
                    }
                    &v["markPrice"]
                };
                let mark = crate::decimal(value, binding.contract.units().price_decimals)?;
                if mark <= 0 {
                    return Err("invalid mark price".into());
                }
                self.mark = Some(mark);
                self.stage = Stage::Commit;
            }
            Stage::Commit => {
                if !session.private_ready() {
                    return Ok(Progress::Pending);
                }
                let ttl = self
                    .policy
                    .health_ttl_ms
                    .checked_mul(1_000_000)
                    .ok_or("transport TTL overflow")?;
                let Some((public_until, private_until)) = session.transport_deadlines(ttl) else {
                    return Ok(Progress::Pending);
                };
                if now >= public_until || now >= private_until {
                    return Ok(Progress::Pending);
                }

                let before = account::decode(
                    binding,
                    &self
                        .account_before
                        .as_ref()
                        .ok_or("account before absent")?
                        .body,
                    &self
                        .positions_before
                        .as_ref()
                        .ok_or("positions before absent")?
                        .body,
                )?;
                let after = account::decode(
                    binding,
                    &self
                        .account_after
                        .as_ref()
                        .ok_or("account after absent")?
                        .body,
                    &self
                        .positions_after
                        .as_ref()
                        .ok_or("positions after absent")?
                        .body,
                )?;
                if before.position != after.position
                    || before.equivalent_cash != after.equivalent_cash
                    || self
                        .config_updates_at_proof
                        .is_some_and(|n| n != config_updates(engine.state()))
                {
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
                }
                let mut orders = history_facts::orders(binding, &self.order_rows)?;
                for found in &self.lookup_orders {
                    if !orders
                        .iter()
                        .any(|o| o.exchange_order_id == found.exchange_order_id)
                    {
                        orders.push(found.clone());
                    }
                }
                let orders = merge_active(orders, &self.active_orders)?;
                let clients: BTreeMap<_, _> = orders
                    .iter()
                    .filter_map(|o| {
                        o.client_id
                            .as_ref()
                            .map(|c| (o.exchange_order_id.clone(), c.clone()))
                    })
                    .collect();
                // Orders this system did not place: no client id, or one
                // outside this deployment's namespace. Binance documents
                // liquidation ("autoclose-"), ADL ("adl_autoclose") and
                // delivery/delisting settlement ("settlement_autoclose-")
                // client ids; a manual order has the venue's own. They are
                // not order evidence of the kernel's orders and never order
                // facts. Their fills, if any, are external fills (the session
                // latches account_refresh_required) and show as a position or
                // cash difference. One still open means activity this
                // system does not control in its dedicated account: the
                // cycle does not commit and the account stays unreconciled.
                let (orders, external): (Vec<_>, Vec<_>) = orders.into_iter().partition(|o| {
                    o.client_id
                        .as_deref()
                        .is_some_and(|c| binding.order_id(c).is_ok())
                });
                let mut fills = history_facts::fills(binding, &self.fill_rows, &clients)?;
                attribute_known_trades(binding, engine.state(), &mut fills)?;
                history_facts::enrich_fees(binding, &mut fills, &self.cash_rows)?;
                let extra = history_facts::cash(binding, &self.cash_rows)?;
                let bound = engine.state().config.maximum_frame_facts;
                if bound == 0 {
                    return Err("zero recovery fact bound".into());
                }
                for chunk in fills.fills.chunks(bound) {
                    let mut batch = fills.clone();
                    batch.fills = chunk.to_vec();
                    session.apply_history(engine, &batch, vec![], now)?;
                }
                let mut empty = fills.clone();
                empty.fills.clear();
                for chunk in extra.chunks(bound) {
                    session.apply_history(engine, &empty, chunk.to_vec(), now)?;
                }
                if fills.fills.is_empty() && extra.is_empty() {
                    session.apply_history(engine, &empty, vec![], now)?;
                }
                // Final order statuses are applied only when the accumulated
                // individual execution records agree with cumulative evidence.
                let pending: Vec<_> = engine
                    .state()
                    .commands
                    .iter()
                    .filter(|(_, i)| {
                        matches!(
                            i.status,
                            mm_core::engine::CommandStatus::Attempted
                                | mm_core::engine::CommandStatus::Unknown
                        )
                    })
                    .map(|(id, _)| *id)
                    .collect();
                for id in pending {
                    for order in &orders {
                        if let Ok(receipt) =
                            crate::reconcile::receipt(binding, engine.state(), id, order, now)
                        {
                            engine.apply(Event::Receipt(receipt))?;
                            break;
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
                let watermarks = overlap_watermarks(
                    self.watermarks_before
                        .as_ref()
                        .ok_or("pre-read watermarks absent")?,
                    self.transport_after_reads
                        .ok_or("post-read transport cursor absent")?,
                )?;
                // Wait (within the cycle bound) for the private stream to
                // show it was alive after the account reads.
                if engine
                    .state()
                    .source_sequences
                    .get("private/transport")
                    .is_none_or(|(n, _)| *n < watermarks["private/transport"])
                {
                    return Ok(Progress::Pending);
                }
                let mut hashes = self.hashes.clone();
                hashes.extend(before.evidence_hashes);
                hashes.extend(after.evidence_hashes);
                let report = session.recover(
                    engine,
                    Coverage {
                        started_ns: self.started_ns,
                        completed_ns: now,
                        private_watermarks: watermarks,
                        fills_complete: !self.incomplete.contains("fills"),
                        cash_complete: !self.incomplete.contains("cash"),
                        orders_complete: !self.incomplete.contains("orders"),
                        equivalent_cash: after.equivalent_cash,
                        equivalent_cash_tolerance: after.equivalent_cash_tolerance,
                        position: after.position,
                        evidence_hashes: hashes,
                    },
                    &orders,
                )?;
                if !report.issues.is_empty() {
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
                }
                // Advance the watermark only after a clean reconciliation.
                if checkpoint(engine.state()).is_none_or(|through| self.end_ms > through) {
                    engine.apply(Event::EvidenceFrame(Box::new(mm_core::input::Frame {
                        run_id: binding.deployment.clone(),
                        identity: binding.contract.identity.clone(),
                        source: CHECKPOINT_SOURCE.into(),
                        sequence: self.end_ms,
                        receive_ns: now,
                        wall_time_ns: now,
                        exchange_time_ns: None,
                        evidence_hash: crate::hash(
                            serde_json::to_string(&(
                                CHECKPOINT_SOURCE,
                                self.end_ms,
                                &report.snapshot_hash,
                            ))
                            .map_err(|e| e.to_string())?
                            .as_bytes(),
                        ),
                        facts: vec![],
                        delivered: None,
                        continuous: None,
                    })))?;
                }
                if let Some(strategy_until) = strategy_valid_until_ns {
                    let until = now
                        .checked_add(
                            self.policy
                                .health_ttl_ms
                                .checked_mul(1_000_000)
                                .ok_or("health TTL overflow")?,
                        )
                        .ok_or("health TTL overflow")?;
                    let last_private = engine
                        .state()
                        .source_sequences
                        .get("private/transport")
                        .ok_or("private transport absent")?;
                    let _ = last_private; // Transport freshness is verified by the service driver.
                    if strategy_until <= now {
                        return Err("model/policy permit expired during recovery".into());
                    }
                    let version = engine
                        .state()
                        .sequence
                        .checked_add(1)
                        .ok_or("account fact version overflow")?;
                    engine.apply(Event::Health(AccountHealth {
                        observed_ns: now,
                        valid_until_ns: until,
                        mark_price: self.mark.ok_or("mark absent")?,
                        equity: after.equity,
                        free_margin: after.free_margin,
                        position_equity: after.position_equity,
                        reconciled_position: after.position,
                        facts_version: version,
                        public_valid_until_ns: public_until,
                        private_valid_until_ns: private_until,
                        strategy_valid_until_ns: until.min(strategy_until),
                        transport_valid_until_ns: public_until.min(private_until),
                        book_epoch: engine.state().book.epoch,
                        book_sequence: engine.state().book.sequence,
                    }))?;
                }
                self.stage = Stage::Done;
                return Ok(Progress::Recovered);
            }
            Stage::Done => return Ok(Progress::Recovered),
        }
        Ok(Progress::Pending)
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
    for (id, managed) in &engine.state().orders {
        if managed.order.terminal || managed.order.pending != mm_core::orders::Pending::None {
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

/// Retained history does not enumerate every currently active order. Merge the
/// independently queried live snapshot and keep contradictions blocked instead
/// of treating absence as cancel. A terminal history order (e.g. a rejected
/// placement) that shares a client id with a different live order would let
/// recovery confirm the wrong one, so that is a contradiction too.
fn merge_active(
    mut orders: Vec<crate::private::Order>,
    active: &[crate::private::Order],
) -> Result<Vec<crate::private::Order>> {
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
                return Err("active order conflicts with terminal history".into());
            }
            *old = active.clone();
        } else {
            orders.push(active.clone());
        }
    }
    Ok(orders)
}

#[cfg(test)]
mod merge_tests {
    use super::*;
    use crate::private::Order;
    fn order(exchange: &str, client: &str, terminal: bool) -> Order {
        Order {
            client_id: Some(client.into()),
            exchange_order_id: exchange.into(),
            symbol: "PF_XBTUSD".into(),
            price: Some(495),
            side: 1,
            total: 1,
            filled: 0,
            terminal,
            evidence_hash: "a".repeat(64),
        }
    }
    #[test]
    fn rejected_history_order_never_shadows_a_live_order_with_its_client_id() {
        let history = vec![order("u-rejected", "c", true)];
        assert!(merge_active(history, &[order("u-live", "c", false)]).is_err());
    }
    #[test]
    fn live_snapshot_replaces_open_history_and_adds_unseen_orders() {
        let history = vec![order("u-a", "a", false), order("u-old", "b", true)];
        let mut live = order("u-a", "a", false);
        live.filled = 1;
        let merged = merge_active(history, &[live, order("u-c", "c", false)]).unwrap();
        assert_eq!(merged.len(), 3);
        assert_eq!(merged[0].filled, 1);
        assert!(merge_active(vec![order("u-a", "a", true)], &[order("u-a", "a", false)]).is_err());
    }
}

/// Error the service read layer returns for a non-2xx or error-body reply.
const LOOKUP_REJECTED: &str = crate::service::QUERY_REJECTED;

/// Binance history is filtered by order creation time, so a managed order
/// created before the window is absent from it. Query such orders one by one
/// when the core still needs their state: bounded by live/pending orders.
/// Kraken order history is per event and already covers the window.
fn lookup_candidates(
    binding: &Binding,
    state: &mm_core::engine::State,
    window: &[crate::private::Order],
    active: &[crate::private::Order],
) -> Result<Vec<String>> {
    if binding.venue != Venue::Binance {
        return Ok(vec![]);
    }
    let seen: BTreeSet<_> = window
        .iter()
        .chain(active)
        .filter_map(|o| o.client_id.clone())
        .collect();
    let mut out = Vec::new();
    for (id, managed) in &state.orders {
        if managed.order.terminal && managed.order.pending == mm_core::orders::Pending::None {
            continue;
        }
        let client_id = binding.client_id(*id)?;
        if !seen.contains(&client_id) {
            out.push(client_id);
        }
    }
    // Pop from the back; keep a deterministic ascending query order.
    out.reverse();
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
/// Binance trade history names only the exchange order id. A re-read trade
/// whose order predates the window is attributed through the core order that
/// already recorded that execution identity; anything else stays unattributed
/// and fails closed in the fill registry.
fn attribute_known_trades(
    binding: &Binding,
    state: &mm_core::engine::State,
    evidence: &mut crate::private::PrivateEvidence,
) -> Result<()> {
    for fill in evidence.fills.iter_mut().filter(|f| f.client_id.is_none()) {
        let (trade, _) = crate::private::trade_identity(binding, &fill.symbol, &fill.external_id)?;
        let mut owners = state
            .orders
            .iter()
            .filter(|(_, m)| m.order.has_trade(trade))
            .map(|(id, _)| *id);
        if let Some(id) = owners.next() {
            if owners.next().is_some() {
                return Err("execution recorded on several core orders".into());
            }
            fill.client_id = Some(binding.client_id(id)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mm_core::{
        engine::{ManagedOrder, State},
        orders::{Order, Pending},
    };

    fn fixture(name: &str) -> (Binding, State) {
        let raw = match name {
            "binance" => include_str!("../../../examples/binance-service.json"),
            _ => include_str!("../../../examples/kraken-service.json"),
        };
        let v: Value = serde_json::from_str(raw).unwrap();
        let binding: Binding = serde_json::from_value(v["binding"].clone()).unwrap();
        let state = State::new(serde_json::from_value(v["core"].clone()).unwrap()).unwrap();
        (binding, state)
    }

    fn managed(terminal: bool, pending: Pending) -> ManagedOrder {
        let mut order = Order::new(1, 1000).unwrap();
        order.pending = pending;
        order.terminal = terminal;
        ManagedOrder {
            order,
            generation: 1,
            price: 1000,
            reduce_only: false,
        }
    }

    fn known(binding: &Binding, id: u64) -> crate::private::Order {
        crate::private::Order {
            client_id: Some(binding.client_id(id).unwrap()),
            exchange_order_id: format!("x{id}"),
            symbol: binding.contract.identity.instrument.clone(),
            price: None,
            side: 1,
            total: 1000,
            filled: 0,
            terminal: false,
            evidence_hash: crate::hash(b"x"),
        }
    }

    #[test]
    fn binance_lookups_cover_only_unseen_live_or_pending_orders() {
        let (binding, mut state) = fixture("binance");
        state.orders.insert(1, managed(true, Pending::None));
        state.orders.insert(2, managed(false, Pending::None));
        state.orders.insert(3, managed(false, Pending::None));
        state
            .orders
            .insert(4, managed(true, Pending::UnknownCancel));
        state.orders.insert(5, managed(false, Pending::None));
        let window = [known(&binding, 5)];
        let active = [known(&binding, 2)];
        let mut got = lookup_candidates(&binding, &state, &window, &active).unwrap();
        got.reverse();
        assert_eq!(
            got,
            vec![binding.client_id(3).unwrap(), binding.client_id(4).unwrap()]
        );
        let (kraken, mut kstate) = fixture("kraken");
        kstate.orders.insert(3, managed(false, Pending::None));
        assert!(
            lookup_candidates(&kraken, &kstate, &[], &[])
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn rereads_of_pre_window_trades_attribute_to_recording_order() {
        let (binding, mut state) = fixture("binance");
        let symbol = binding.contract.identity.instrument.clone();
        let (trade, _) = crate::private::trade_identity(&binding, &symbol, "42").unwrap();
        let mut order = managed(false, Pending::None);
        order.order.fill(trade, 10).unwrap();
        state.orders.insert(9, order);
        state.orders.insert(10, managed(false, Pending::None));
        let fill = |external: &str| crate::private::Fill {
            external_id: external.into(),
            client_id: None,
            exchange_order_id: "777".into(),
            symbol: symbol.clone(),
            side: 1,
            quantity: 10,
            price: 1000,
            fee: None,
            fee_residual: 0,
            fee_currency: None,
            event_ms: 1,
            evidence_hash: crate::hash(b"f"),
        };
        let mut evidence = crate::private::PrivateEvidence {
            fills: vec![fill("42"), fill("43")],
            orders: vec![],
            removed: vec![],
            raw: Value::Null,
            evidence_hash: crate::hash(b"e"),
        };
        attribute_known_trades(&binding, &state, &mut evidence).unwrap();
        assert_eq!(
            evidence.fills[0].client_id,
            Some(binding.client_id(9).unwrap())
        );
        // Unknown execution of an unknown order stays unattributed (fails closed later).
        assert_eq!(evidence.fills[1].client_id, None);
    }

    #[test]
    fn watermark_window_and_gaps() {
        let (binding, mut state) = fixture("binance");
        let day = 86_400_000;
        let policy = Policy {
            inception_ms: 1_000 * day,
            retained_since_ms: 1_000 * day,
            maximum_pages: 1,
            refresh_ms: 1,
            health_ttl_ms: 2,
            maximum_cycle_ms: 1,
        };
        let end = 1_010 * day;
        assert_eq!(
            history_since(binding.venue, &policy, &state, end).unwrap(),
            policy.inception_ms
        );
        state
            .source_sequences
            .insert(CHECKPOINT_SOURCE.into(), (1_009 * day, crate::hash(b"c")));
        assert_eq!(
            history_since(binding.venue, &policy, &state, end).unwrap(),
            1_009 * day - OVERLAP_MS
        );
        // Wall clock at or before the watermark is never silently accepted.
        assert!(history_since(binding.venue, &policy, &state, 1_009 * day - OVERLAP_MS).is_err());
        let err = history_since(binding.venue, &policy, &state, 1_200 * day).unwrap_err();
        assert!(err.contains("retention gap"), "{err}");
        // Kraken: no venue limit, but the operator retained bound still applies.
        let (kraken, mut kstate) = fixture("kraken");
        kstate
            .source_sequences
            .insert(CHECKPOINT_SOURCE.into(), (1_009 * day, crate::hash(b"c")));
        assert!(history_since(kraken.venue, &policy, &kstate, 1_200 * day).is_ok());
        let late = Policy {
            retained_since_ms: 1_100 * day,
            inception_ms: 1_100 * day,
            ..policy
        };
        // A watermark older than a re-baselined inception clamps to inception.
        assert_eq!(
            history_since(kraken.venue, &late, &kstate, 1_200 * day).unwrap(),
            1_100 * day
        );
        let strict = Policy {
            retained_since_ms: 1_100 * day,
            ..policy
        };
        assert!(history_since(kraken.venue, &strict, &kstate, 1_200 * day).is_err());
    }
}

#[cfg(test)]
mod venue_close_tests {
    //! Audit 2026-11-11 (P3): an order the venue closed on its own stayed
    //! live in the kernel and reported `order_difference` on every cycle.
    //! Synthetic records in-process; not verified on a live venue.
    use super::*;
    use mm_core::{
        engine::{ManagedOrder, State},
        orders::{Order, Pending},
    };

    fn engine(dir: &std::path::Path, pending: Pending) -> (Binding, Engine) {
        let v: Value =
            serde_json::from_str(include_str!("../../../examples/kraken-service.json")).unwrap();
        let binding: Binding = serde_json::from_value(v["binding"].clone()).unwrap();
        let mut state = State::new(serde_json::from_value(v["core"].clone()).unwrap()).unwrap();
        let mut order = Order::new(1, 1000).unwrap();
        order.pending = pending;
        state.orders.insert(
            1,
            ManagedOrder {
                order,
                generation: 1,
                price: 1000,
                reduce_only: false,
            },
        );
        let engine = Engine::from_state(&dir.join("core.wal"), state, 1 << 20).unwrap();
        (binding, engine)
    }

    fn record(binding: &Binding, terminal: bool, filled: i64) -> crate::private::Order {
        crate::private::Order {
            client_id: Some(binding.client_id(1).unwrap()),
            exchange_order_id: "x1".into(),
            symbol: binding.contract.identity.instrument.clone(),
            price: Some(1000),
            side: 1,
            total: 1000,
            filled,
            terminal,
            evidence_hash: crate::hash(b"history row"),
        }
    }

    #[test]
    fn a_terminal_history_record_closes_a_resting_order_the_venue_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let (binding, mut engine) = engine(dir.path(), Pending::None);
        close_venue_terminated(&binding, &mut engine, &[record(&binding, true, 0)]).unwrap();
        assert!(engine.state().orders[&1].order.terminal);
    }

    /// Absence, a live record, a record with executions the kernel has not
    /// booked, and an order with a command pending are not closes.
    #[test]
    fn only_a_matching_final_record_without_a_pending_command_closes() {
        let cases: [(Pending, Vec<(bool, i64)>); 4] = [
            (Pending::None, vec![]),
            (Pending::None, vec![(false, 0)]),
            (Pending::None, vec![(true, 1)]),
            (Pending::UnknownCancel, vec![(true, 0)]),
        ];
        for (pending, records) in cases {
            let dir = tempfile::tempdir().unwrap();
            let (binding, mut engine) = engine(dir.path(), pending);
            let records: Vec<_> = records
                .into_iter()
                .map(|(terminal, filled)| record(&binding, terminal, filled))
                .collect();
            close_venue_terminated(&binding, &mut engine, &records).unwrap();
            assert!(
                !engine.state().orders[&1].order.terminal,
                "{pending:?} {records:?}"
            );
        }
    }
}
