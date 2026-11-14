//! L3 virtual execution for the production replay. This owns venue-side
//! timing, matching outcomes and the simulated account; Core receives only
//! delayed canonical reports and remains the sole order FSM and ledger.

use crate::{
    SimTime,
    accounting::{Account, ContractSpec, FeeRates, Liquidity},
    book::{Fill, Owner, Reject, Side, Submission},
    recorded::{Arrival, Options, Report},
    venue::Venue,
};
use mm_core::{Result, engine::Receipt};
use std::collections::BTreeMap;
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy)]
struct OwnOrder {
    side: Side,
    price_ticks: i64,
    total: i64,
    filled: i64,
}
#[derive(Debug, Clone, Copy)]
struct TerminalOrder {
    side: Side,
    price_ticks: i64,
    total: i64,
    filled: i64,
    status: &'static str,
}
#[derive(Debug, Clone, Copy)]
pub struct OrderStatus {
    pub side: i8,
    pub price: i64,
    pub total: i64,
    pub filled: i64,
    pub status: &'static str,
}

/// Virtual exchange execution schedule attached to one L3 world.
pub struct L3Execution {
    account: Account,
    units: mm_core::Units,
    arrivals: BTreeMap<(u64, u64), Arrival>,
    reports: BTreeMap<(u64, u64), Report>,
    orders: BTreeMap<u64, OwnOrder>,
    completed: BTreeMap<u64, (i64, i64)>,
    terminal_orders: BTreeMap<u64, TerminalOrder>,
    fill_history: Vec<Report>,
    recovered_trade_ids: BTreeSet<u64>,
    sequence: u64,
    place_ns: u64,
    cancel_ns: u64,
    report_ns: u64,
    unknown_receipt_every: u64,
    receipt_timeout_ns: u64,
    receipt_count: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub volume_lots: i64,
    pub rejected_posts: u64,
}

impl L3Execution {
    pub fn new(contract: ContractSpec, options: &Options, start_cash: i128) -> Result<Self> {
        let units = contract.units();
        if units.tick <= 0 || units.lot <= 0 {
            return Err("L3 execution requires positive tick and lot units".into());
        }
        Ok(Self {
            account: Account::new(
                contract,
                FeeRates {
                    maker_millibp: options.maker_fee_millibp,
                    taker_millibp: options.taker_fee_millibp,
                },
                start_cash,
            )?,
            units,
            arrivals: BTreeMap::new(),
            reports: BTreeMap::new(),
            orders: BTreeMap::new(),
            completed: BTreeMap::new(),
            terminal_orders: BTreeMap::new(),
            fill_history: Vec::new(),
            recovered_trade_ids: BTreeSet::new(),
            sequence: 0,
            place_ns: latency_ns(options.place_latency_ms)?,
            cancel_ns: latency_ns(options.cancel_latency_ms)?,
            report_ns: latency_ns(options.report_latency_ms)?,
            unknown_receipt_every: options.unknown_receipt_every,
            receipt_timeout_ns: latency_ns(options.receipt_timeout_ms as f64)?,
            receipt_count: 0,
            maker_fills: 0,
            taker_fills: 0,
            volume_lots: 0,
            rejected_posts: 0,
        })
    }

    pub fn position(&self) -> i64 {
        self.account.ledger.position
    }

    pub fn fees_fine(&self) -> Result<i128> {
        self.account.fees_fine()
    }

    pub fn wealth(&self, mark_ticks: i64) -> Result<i128> {
        let units = self.account.contract.units();
        let position_lots = self.position() / units.lot;
        self.account
            .economic_cash()?
            .checked_add(self.account.contract.notional(mark_ticks, position_lots)?)
            .ok_or_else(|| "L3 wealth overflow".into())
    }

    /// Cancel own resting orders and close only against actual external depth.
    /// `None` means the world lacked enough executable quantity to flatten.
    pub fn close(&mut self, world: &mut Venue, now: u64) -> Result<Option<i128>> {
        if !world.book.own_orders().is_empty() || !self.orders.is_empty() {
            return Err("Core must settle every own order before L3 close".into());
        }
        if now < world.time.0 {
            return Err("L3 close time moved backwards".into());
        }
        world.advance(SimTime(now))?;
        let units = self.account.contract.units();
        if self.position() % units.lot != 0 {
            return Err("L3 position does not align to contract lot".into());
        }
        let position = self.position() / units.lot;
        if position != 0 {
            let side = if position > 0 { Side::Ask } else { Side::Bid };
            let close_lots = position
                .checked_abs()
                .ok_or("L3 close position magnitude overflow")?;
            let execution = world
                .book
                .market(Owner::Own, side, close_lots, SimTime(now))?;
            for fill in &execution.fills {
                self.account
                    .fill(side, fill.price, fill.quantity, Liquidity::Taker)?;
                self.taker_fills = self
                    .taker_fills
                    .checked_add(1)
                    .ok_or("L3 taker fill count overflow")?;
                self.volume_lots = self
                    .volume_lots
                    .checked_add(fill.quantity)
                    .ok_or("L3 volume overflow")?;
            }
            if execution.unfilled != 0 {
                return Ok(None);
            }
        }
        Ok(Some(self.account.economic_cash()?))
    }

    pub fn cash(&self) -> Result<i128> {
        self.account.economic_cash()
    }

    /// Independent active-order snapshot used after Binance private evidence
    /// has latched account reconciliation. The adapter identity is generated
    /// from the same deployment binding used for production commands.
    pub fn recovery_orders(
        &self,
        binding: &exchange_connectors::execution::Binding,
        world: &Venue,
        evidence_hash: &str,
    ) -> Result<Vec<exchange_connectors::private::Order>> {
        world
            .book
            .own_orders()
            .into_iter()
            .map(|resting| {
                let known = self
                    .orders
                    .get(&resting.id)
                    .ok_or("L3 order snapshot missing account state")?;
                let price = resting
                    .price
                    .checked_mul(self.units.tick)
                    .ok_or("L3 order price overflow")?;
                let total = known
                    .total
                    .checked_mul(self.units.lot)
                    .ok_or("L3 order total overflow")?;
                let filled = known
                    .filled
                    .checked_mul(self.units.lot)
                    .ok_or("L3 order fill overflow")?;
                Ok(exchange_connectors::private::Order {
                    client_id: Some(binding.client_id(resting.id)?),
                    exchange_order_id: resting.id.to_string(),
                    symbol: binding.contract.identity.instrument.clone(),
                    price: Some(price),
                    side: i64::from(resting.side.sign()),
                    total,
                    filled,
                    terminal: false,
                    evidence_hash: evidence_hash.to_owned(),
                })
            })
            .collect()
    }

    /// Account-side open-order snapshot for Core recovery. The venue's
    /// accepted-command ledger is independent of Core and is also checked
    /// against the L3 book by the ordinary report path.
    pub fn account_orders(
        &self,
        binding: &exchange_connectors::execution::Binding,
        evidence_hash: &str,
    ) -> Result<Vec<exchange_connectors::private::Order>> {
        self.orders
            .iter()
            .map(|(&id, order)| {
                Ok(exchange_connectors::private::Order {
                    client_id: Some(binding.client_id(id)?),
                    exchange_order_id: id.to_string(),
                    symbol: binding.contract.identity.instrument.clone(),
                    price: Some(
                        order
                            .price_ticks
                            .checked_mul(self.units.tick)
                            .ok_or("L3 order price overflow")?,
                    ),
                    side: i64::from(order.side.sign()),
                    total: order
                        .total
                        .checked_mul(self.units.lot)
                        .ok_or("L3 order total overflow")?,
                    filled: order
                        .filled
                        .checked_mul(self.units.lot)
                        .ok_or("L3 order fill overflow")?,
                    terminal: false,
                    evidence_hash: evidence_hash.to_owned(),
                })
            })
            .collect()
    }

    /// Independent Binance-shaped order status for the exact virtual venue
    /// state. Core still validates it with `Session::confirm_order`.
    pub fn order_status(&self, order_id: u64) -> Result<Option<OrderStatus>> {
        if let Some(order) = self.orders.get(&order_id) {
            let status = if order.filled == 0 {
                "NEW"
            } else {
                "PARTIALLY_FILLED"
            };
            return Ok(Some(OrderStatus {
                side: order.side.sign(),
                price: order
                    .price_ticks
                    .checked_mul(self.units.tick)
                    .ok_or("L3 order price overflow")?,
                total: order
                    .total
                    .checked_mul(self.units.lot)
                    .ok_or("L3 order total overflow")?,
                filled: order
                    .filled
                    .checked_mul(self.units.lot)
                    .ok_or("L3 order fill overflow")?,
                status,
            }));
        }
        self.terminal_orders
            .get(&order_id)
            .map(|order| -> Result<OrderStatus> {
                Ok(OrderStatus {
                    side: order.side.sign(),
                    price: order
                        .price_ticks
                        .checked_mul(self.units.tick)
                        .ok_or("L3 order price overflow")?,
                    total: order
                        .total
                        .checked_mul(self.units.lot)
                        .ok_or("L3 order total overflow")?,
                    filled: order
                        .filled
                        .checked_mul(self.units.lot)
                        .ok_or("L3 order fill overflow")?,
                    status: order.status,
                })
            })
            .transpose()
    }

    pub fn fill_history(&self) -> &[Report] {
        &self.fill_history
    }

    pub fn mark_fill_recovered(&mut self, trade_id: u64) {
        self.recovered_trade_ids.insert(trade_id);
    }

    pub fn fill_was_recovered(&self, trade_id: u64) -> bool {
        self.recovered_trade_ids.contains(&trade_id)
    }

    pub fn submit(&mut self, now: u64, arrival: Arrival) -> Result<()> {
        let delay = match arrival {
            Arrival::Cancel { .. } => self.cancel_ns,
            _ => self.place_ns,
        };
        let at = now.checked_add(delay).ok_or("L3 arrival time overflow")?;
        let key = (at, self.next_sequence()?);
        self.arrivals.insert(key, arrival);
        Ok(())
    }

    pub fn next_event(&self) -> Option<u64> {
        match (
            self.arrivals.first_key_value().map(|(key, _)| key.0),
            self.reports.first_key_value().map(|(key, _)| key.0),
        ) {
            (Some(a), Some(r)) => Some(a.min(r)),
            (a, r) => a.or(r),
        }
    }

    /// Apply commands whose latency has elapsed against the shared L3 world.
    /// Returned fills are initiated by this account and must be broadcast as
    /// public trades as well as delivered later on the private stream.
    pub fn arrive(&mut self, world: &mut Venue, now: u64) -> Result<Vec<Fill>> {
        if now < world.time.0 {
            return Err("L3 command time moved backwards".into());
        }
        world.advance(SimTime(now))?;
        let mut own_aggressor_fills = Vec::new();
        while let Some((&key, _)) = self.arrivals.first_key_value() {
            if key.0 > now {
                break;
            }
            let arrival = self.arrivals.remove(&key).ok_or("L3 arrival disappeared")?;
            own_aggressor_fills.extend(self.apply_arrival(world, key.0, arrival)?);
        }
        Ok(own_aggressor_fills)
    }

    /// Apply one external market event to virtual account truth. Only an own
    /// resting maker fill changes this account; Core learns it through `due`.
    pub fn market_event(&mut self, applied: &crate::venue::Applied) -> Result<()> {
        for fill in &applied.fills {
            if fill.maker_owner != Owner::Own {
                continue;
            }
            if fill.aggressor_owner != Owner::External {
                return Err("external L3 event has a non-external aggressor".into());
            }
            self.book_fill(
                fill.time.0,
                fill.maker_id,
                fill.maker_side,
                fill.price,
                fill.quantity,
                Liquidity::Maker,
                "LIMIT",
                "GTX",
                false,
            )?;
        }
        Ok(())
    }

    pub fn due(&mut self, now: u64) -> Vec<(u64, Report)> {
        let mut due = Vec::new();
        while let Some((&key, _)) = self.reports.first_key_value() {
            if key.0 > now {
                break;
            }
            if let Some(report) = self.reports.remove(&key) {
                due.push((key.0, report));
            }
        }
        due
    }

    fn apply_arrival(&mut self, world: &mut Venue, at: u64, arrival: Arrival) -> Result<Vec<Fill>> {
        match arrival {
            Arrival::Post {
                command_id,
                order_id,
                side,
                price,
                total,
            } => {
                let (side, price_ticks, lots) = self.decode(side, price, total)?;
                match world.book.submit_limit(
                    order_id,
                    Owner::Own,
                    side,
                    price_ticks,
                    lots,
                    true,
                    SimTime(at),
                )? {
                    Submission::Rejected(Reject::PostOnlyWouldCross) => {
                        self.rejected_posts = self
                            .rejected_posts
                            .checked_add(1)
                            .ok_or("L3 rejected post count overflow")?;
                        self.completed.insert(order_id, (total, 0));
                        self.response(
                            at,
                            command_id,
                            400,
                            -5022,
                            "GTX post-only order would have matched",
                        )?;
                    }
                    Submission::Accepted { fills, rested } => {
                        if !fills.is_empty() || rested != lots {
                            return Err("post-only order unexpectedly executed".into());
                        }
                        self.orders.insert(
                            order_id,
                            OwnOrder {
                                side,
                                price_ticks,
                                total: lots,
                                filled: 0,
                            },
                        );
                        self.receipt(at, command_id, true, total, 0, false)?;
                    }
                }
                Ok(vec![])
            }
            Arrival::Cancel {
                command_id,
                order_id,
            } => {
                if world.book.cancel(order_id).is_some() {
                    let order = self
                        .orders
                        .remove(&order_id)
                        .ok_or("L3 live order state absent")?;
                    let total = order
                        .total
                        .checked_mul(self.units.lot)
                        .ok_or("cancel total overflow")?;
                    let filled = order
                        .filled
                        .checked_mul(self.units.lot)
                        .ok_or("cancel fill overflow")?;
                    self.completed.insert(order_id, (total, filled));
                    self.terminal_orders.insert(
                        order_id,
                        TerminalOrder {
                            side: order.side,
                            price_ticks: order.price_ticks,
                            total: order.total,
                            filled: order.filled,
                            status: "CANCELED",
                        },
                    );
                    self.receipt(at, command_id, true, total, filled, true)?;
                } else if let Some(&(total, filled)) = self.completed.get(&order_id) {
                    self.receipt(at, command_id, true, total, filled, true)?;
                } else {
                    self.response(at, command_id, 400, -2011, "Unknown order sent")?;
                }
                Ok(vec![])
            }
            Arrival::Amend {
                command_id,
                order_id,
                price,
                total,
            } => {
                let Some(old) = self.orders.get(&order_id).copied() else {
                    self.response(at, command_id, 400, -2013, "Order does not exist")?;
                    return Ok(vec![]);
                };
                let (side, price_ticks, lots) = self.decode(old.side.sign(), price, total)?;
                let remaining = lots
                    .checked_sub(old.filled)
                    .ok_or("amend quantity underflow")?;
                if remaining <= 0 {
                    self.response(
                        at,
                        command_id,
                        400,
                        -5022,
                        "Amended quantity is not above executed quantity",
                    )?;
                    return Ok(vec![]);
                }
                if lots == old.total
                    && world
                        .book
                        .order(order_id)
                        .is_some_and(|current| current.price == price_ticks)
                {
                    self.response(at, command_id, 400, -5027, "No need to modify the order")?;
                    return Ok(vec![]);
                }
                world.book.cancel(order_id);
                match world.book.submit_limit(
                    order_id,
                    Owner::Own,
                    side,
                    price_ticks,
                    remaining,
                    true,
                    SimTime(at),
                )? {
                    Submission::Rejected(Reject::PostOnlyWouldCross) => {
                        self.orders.remove(&order_id);
                        let total = old
                            .total
                            .checked_mul(self.units.lot)
                            .ok_or("amended order total quantity overflow")?;
                        let filled = old
                            .filled
                            .checked_mul(self.units.lot)
                            .ok_or("amended order fill quantity overflow")?;
                        let price = old
                            .price_ticks
                            .checked_mul(self.units.tick)
                            .ok_or("amended order price overflow")?;
                        self.completed.insert(order_id, (total, filled));
                        self.terminal_orders.insert(
                            order_id,
                            TerminalOrder {
                                side: old.side,
                                price_ticks: old.price_ticks,
                                total: old.total,
                                filled: old.filled,
                                status: "CANCELED",
                            },
                        );
                        self.response(
                            at,
                            command_id,
                            400,
                            -5022,
                            "GTX amendment would have matched",
                        )?;
                        self.schedule_report(
                            at.checked_add(1)
                                .ok_or("amend cancellation time overflow")?,
                            Report::L3OrderUpdate {
                                order_id,
                                side: old.side.sign(),
                                price,
                                total,
                                filled,
                                status: "CANCELED",
                                execution_type: "CANCELED",
                            },
                        )?;
                    }
                    Submission::Accepted { fills, rested } => {
                        if !fills.is_empty() || rested != remaining {
                            return Err("amended post-only order unexpectedly executed".into());
                        }
                        self.orders.insert(
                            order_id,
                            OwnOrder {
                                side,
                                price_ticks,
                                total: lots,
                                filled: old.filled,
                            },
                        );
                        self.receipt(
                            at,
                            command_id,
                            true,
                            total,
                            old.filled
                                .checked_mul(self.units.lot)
                                .ok_or("amended order fill quantity overflow")?,
                            false,
                        )?;
                    }
                }
                Ok(vec![])
            }
            Arrival::Reduce {
                command_id,
                side,
                total,
                limit,
            } => self.reduce(world, at, command_id, side, total, limit),
        }
    }

    fn reduce(
        &mut self,
        world: &mut Venue,
        at: u64,
        command_id: u64,
        side: i8,
        total: i64,
        limit: Option<i64>,
    ) -> Result<Vec<Fill>> {
        if total <= 0
            || total % self.units.lot != 0
            || limit.is_some_and(|p| p <= 0 || p % self.units.tick != 0)
        {
            return Err("L3 reduce does not align to contract units".into());
        }
        let side = Side::from_sign(side)?;
        if self.position() % self.units.lot != 0 {
            return Err("L3 reduce position is not lot aligned".into());
        }
        let position = self.position() / self.units.lot;
        let closable = if position.signum() == i64::from(side.sign()) {
            position
                .checked_abs()
                .ok_or("L3 reduce position magnitude overflow")?
        } else {
            0
        };
        if closable == 0 {
            self.response(at, command_id, 400, -2024, "Position is not sufficient")?;
            return Ok(Vec::new());
        }
        let lots = (total / self.units.lot).min(closable);
        let price = limit.map(|p| p / self.units.tick);
        let execution = if lots == 0 {
            None
        } else if let Some(price) = price {
            Some(
                world
                    .book
                    .limit_ioc(Owner::Own, side, price, lots, SimTime(at))?,
            )
        } else {
            Some(world.book.market(Owner::Own, side, lots, SimTime(at))?)
        };
        let mut own_fills = Vec::new();
        let mut filled = 0i64;
        if let Some(execution) = execution {
            self.orders.insert(
                command_id,
                OwnOrder {
                    side,
                    price_ticks: price.unwrap_or(0),
                    total: total / self.units.lot,
                    filled: 0,
                },
            );
            for fill in execution.fills {
                if fill.aggressor_owner != Owner::Own {
                    return Err("reduce fill lacks own aggressor identity".into());
                }
                filled = filled
                    .checked_add(fill.quantity)
                    .ok_or("reduce fill overflow")?;
                self.book_fill(
                    at,
                    command_id,
                    side,
                    fill.price,
                    fill.quantity,
                    Liquidity::Taker,
                    if limit.is_some() { "LIMIT" } else { "MARKET" },
                    if limit.is_some() { "IOC" } else { "GTC" },
                    true,
                )?;
                own_fills.push(fill);
            }
        }
        let total_atoms = total;
        let filled_atoms = filled
            .checked_mul(self.units.lot)
            .ok_or("reduce quantity overflow")?;
        self.orders.remove(&command_id);
        self.completed
            .insert(command_id, (total_atoms, filled_atoms));
        self.terminal_orders.insert(
            command_id,
            TerminalOrder {
                side,
                price_ticks: price.unwrap_or(0),
                total: total / self.units.lot,
                filled,
                status: if filled_atoms == total_atoms {
                    "FILLED"
                } else {
                    "EXPIRED"
                },
            },
        );
        self.mark_last_order_fill_terminal(command_id);
        self.receipt(at, command_id, true, total_atoms, filled_atoms, true)?;
        Ok(own_fills)
    }

    fn decode(&self, side: i8, price: i64, quantity: i64) -> Result<(Side, i64, i64)> {
        if price <= 0
            || quantity <= 0
            || price % self.units.tick != 0
            || quantity % self.units.lot != 0
        {
            return Err("L3 command does not align to contract units".into());
        }
        Ok((
            Side::from_sign(side)?,
            price / self.units.tick,
            quantity / self.units.lot,
        ))
    }

    #[allow(clippy::too_many_arguments)] // the parameters form one venue fill event
    fn book_fill(
        &mut self,
        at: u64,
        order_id: u64,
        side: Side,
        price: i64,
        lots: i64,
        liquidity: Liquidity,
        order_type: &'static str,
        time_in_force: &'static str,
        reduce_only: bool,
    ) -> Result<()> {
        let (trade_id, fee, fee_residual) = self.account.fill(side, price, lots, liquidity)?;
        match liquidity {
            Liquidity::Maker => {
                self.maker_fills = self
                    .maker_fills
                    .checked_add(1)
                    .ok_or("L3 maker fill count overflow")?;
            }
            Liquidity::Taker => {
                self.taker_fills = self
                    .taker_fills
                    .checked_add(1)
                    .ok_or("L3 taker fill count overflow")?;
            }
        }
        self.volume_lots = self
            .volume_lots
            .checked_add(lots)
            .ok_or("L3 volume overflow")?;
        let (total, filled, complete, order_total, order_filled, order_price) = {
            let order = self.orders.entry(order_id).or_insert(OwnOrder {
                side,
                price_ticks: price,
                total: lots,
                filled: 0,
            });
            if order.side != side {
                return Err("L3 fill side differs from order".into());
            }
            order.filled = order
                .filled
                .checked_add(lots)
                .ok_or("L3 fill total overflow")?;
            (
                order
                    .total
                    .checked_mul(self.units.lot)
                    .ok_or("L3 order total overflow")?,
                order
                    .filled
                    .checked_mul(self.units.lot)
                    .ok_or("L3 filled total overflow")?,
                order.filled >= order.total,
                order.total,
                order.filled,
                order.price_ticks,
            )
        };
        let price = price
            .checked_mul(self.units.tick)
            .ok_or("L3 fill price overflow")?;
        let order_price = order_price
            .checked_mul(self.units.tick)
            .ok_or("L3 order report price overflow")?;
        let quantity = lots
            .checked_mul(self.units.lot)
            .ok_or("L3 fill quantity overflow")?;
        let report = Report::L3Fill {
            order_id,
            trade_id,
            side: side.sign(),
            quantity,
            price,
            order_price,
            order_type,
            time_in_force,
            reduce_only,
            maker: liquidity == Liquidity::Maker,
            fee,
            fee_residual,
            total,
            cumulative: filled,
            terminal: complete,
        };
        self.fill_history.push(report.clone());
        self.schedule_report(at, report)?;
        if complete {
            self.completed.insert(order_id, (total, filled));
            self.terminal_orders.insert(
                order_id,
                TerminalOrder {
                    side,
                    price_ticks: order_price,
                    total: order_total,
                    filled: order_filled,
                    status: "FILLED",
                },
            );
            self.orders.remove(&order_id);
        }
        Ok(())
    }

    fn receipt(
        &mut self,
        at: u64,
        command_id: u64,
        accepted: bool,
        total: i64,
        filled: i64,
        terminal: bool,
    ) -> Result<()> {
        self.receipt_count = self
            .receipt_count
            .checked_add(1)
            .ok_or("L3 receipt counter overflow")?;
        if self.unknown_receipt_every > 0
            && self
                .receipt_count
                .is_multiple_of(self.unknown_receipt_every)
        {
            let timeout = self
                .receipt_timeout_ns
                .max(self.report_ns)
                .checked_add(1)
                .ok_or("L3 timeout deadline overflow")?;
            return self.schedule_report_after(at, Report::Timeout { command_id }, timeout);
        }
        self.schedule_report(
            at,
            Report::Receipt(Receipt {
                command_id,
                accepted,
                total,
                filled,
                terminal,
                evidence: format!("l3-sim:{command_id}:{at}"),
            }),
        )
    }

    fn response(
        &mut self,
        at: u64,
        command_id: u64,
        status: u16,
        code: i64,
        message: &str,
    ) -> Result<()> {
        self.schedule_report(
            at,
            Report::Response {
                command_id,
                status,
                body: serde_json::to_vec(&serde_json::json!({"code": code, "msg": message}))
                    .map_err(|error| error.to_string())?,
            },
        )
    }

    fn mark_last_order_fill_terminal(&mut self, order_id: u64) {
        for report in self.reports.values_mut().rev() {
            if let Report::L3Fill {
                order_id: report_order_id,
                terminal,
                ..
            } = report
                && *report_order_id == order_id
            {
                *terminal = true;
                break;
            }
        }
    }

    fn schedule_report(&mut self, at: u64, report: Report) -> Result<()> {
        self.schedule_report_after(at, report, self.report_ns)
    }

    fn schedule_report_after(&mut self, at: u64, report: Report, delay_ns: u64) -> Result<()> {
        let deadline = at
            .checked_add(delay_ns)
            .ok_or("L3 report deadline overflow")?;
        let key = (deadline, self.next_sequence()?);
        self.reports.insert(key, report);
        Ok(())
    }

    fn next_sequence(&mut self) -> Result<u64> {
        self.sequence = self
            .sequence
            .checked_add(1)
            .ok_or("L3 event sequence overflow")?;
        Ok(self.sequence)
    }
}

fn latency_ns(ms: f64) -> Result<u64> {
    let ns = ms * 1_000_000.0;
    if !ms.is_finite() || ms < 0.0 || !ns.is_finite() || ns >= u64::MAX as f64 {
        return Err("L3 latency outside nanosecond clock range".into());
    }
    Ok(ns.round() as u64)
}
