//! Automatic bounded account/history recovery. No state is unlocked until the
//! independent account valuation, full retained history and private overlap agree.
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
use std::collections::BTreeMap;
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
    AccountBefore,
    PositionsBefore,
    ActiveOrders,
    Orders,
    Fills,
    Cash,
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
    account_before: Option<Response>,
    positions_before: Option<Response>,
    active_orders: Vec<crate::private::Order>,
    account_after: Option<Response>,
    positions_after: Option<Response>,
    pager: Pager,
    order_rows: Vec<Value>,
    fill_rows: Vec<Value>,
    cash_rows: Vec<Value>,
    hashes: Vec<String>,
    mark: Option<i64>,
}
impl Recovery {
    pub fn new(binding: Binding, policy: Policy, started_ns: u64, end_ms: u64) -> Result<Self> {
        policy.validate()?;
        if end_ms <= policy.inception_ms {
            return Err("recovery boundary is not after inception".into());
        }
        let pager = Pager::new(
            binding,
            Kind::Orders,
            policy.inception_ms,
            end_ms,
            policy.maximum_pages,
        )?;
        Ok(Self {
            policy,
            stage: Stage::Instrument,
            started_ns,
            end_ms,
            account_before: None,
            positions_before: None,
            active_orders: vec![],
            account_after: None,
            positions_after: None,
            pager,
            order_rows: vec![],
            fill_rows: vec![],
            cash_rows: vec![],
            hashes: vec![],
            mark: None,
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
                let r = io.query(engine, binding, Query::Instruments, None)?;
                crate::instrument::validate(binding, &r.body)?;
                self.hashes.push(crate::hash(&r.body));
                self.stage = Stage::AccountBefore;
            }
            Stage::AccountBefore => {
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
                self.stage = Stage::Orders;
            }
            Stage::Orders | Stage::Fills | Stage::Cash => {
                let rows = io.page(engine, binding, &mut self.pager)?;
                match self.stage {
                    Stage::Orders => self.order_rows.extend(rows),
                    Stage::Fills => self.fill_rows.extend(rows),
                    Stage::Cash => self.cash_rows.extend(rows),
                    _ => unreachable!(),
                }
                if self.pager.complete {
                    self.hashes.extend(self.pager.evidence_hashes.clone());
                    match self.stage {
                        Stage::Orders => {
                            self.pager = Pager::new(
                                binding.clone(),
                                Kind::Fills,
                                self.policy.inception_ms,
                                self.end_ms,
                                self.policy.maximum_pages,
                            )?;
                            self.stage = Stage::Fills;
                        }
                        Stage::Fills => {
                            self.pager = Pager::new(
                                binding.clone(),
                                Kind::Cash,
                                self.policy.inception_ms,
                                self.end_ms,
                                self.policy.maximum_pages,
                            )?;
                            self.stage = Stage::Cash;
                        }
                        Stage::Cash => {
                            self.stage = Stage::AccountAfter;
                        }
                        _ => unreachable!(),
                    }
                }
            }
            Stage::AccountAfter => {
                self.account_after = Some(io.query(engine, binding, Query::Account, None)?);
                self.stage = Stage::PositionsAfter;
            }
            Stage::PositionsAfter => {
                self.positions_after = Some(io.query(engine, binding, Query::Positions, None)?);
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
                {
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
                }
                let orders = merge_active(
                    history_facts::orders(binding, &self.order_rows)?,
                    &self.active_orders,
                )?;
                let clients: BTreeMap<_, _> = orders
                    .iter()
                    .filter_map(|o| {
                        o.client_id
                            .as_ref()
                            .map(|c| (o.exchange_order_id.clone(), c.clone()))
                    })
                    .collect();
                let mut fills = history_facts::fills(binding, &self.fill_rows, &clients)?;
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
                let watermarks: BTreeMap<_, _> = engine
                    .state()
                    .source_sequences
                    .iter()
                    .filter(|(s, _)| s.starts_with("private/") && s.as_str() != "private/history")
                    .map(|(s, (n, _))| (s.clone(), *n))
                    .collect();
                if !watermarks.contains_key("private/transport") {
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
                        fills_complete: true,
                        cash_complete: true,
                        orders_complete: true,
                        equivalent_cash: after.equivalent_cash,
                        position: after.position,
                        evidence_hashes: hashes,
                    },
                    &orders,
                )?;
                if !report.issues.is_empty() {
                    self.stage = Stage::Done;
                    return Ok(Progress::AccountChanged);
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
