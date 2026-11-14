//! Execution model for replayed market observations.
//!
//! The connector decodes Binance input and feeds canonical market facts to the
//! production core. This module owns replay-specific queue uncertainty and
//! virtual command timing; `accounting::Account` remains the sole owner of
//! simulated cash, position, fees and the exact ledger.

use crate::accounting::{Account, ContractSpec, FeeRates, Liquidity, rate_amount};
use crate::book::Side;
use mm_core::{Result, engine::Receipt};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Where an own order stands in its level's queue.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueBound {
    #[default]
    /// Ahead of every visible quantity at its price.
    Front,
    /// Behind every quantity visible at its price when it arrived.
    Back,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Options {
    pub place_latency_ms: f64,
    pub cancel_latency_ms: f64,
    pub report_latency_ms: f64,
    #[serde(default)]
    pub maker_fee_millibp: i64,
    pub taker_fee_millibp: i64,
    /// Fixed-spread baseline: lots per order, posted at each touch.
    pub fixed_lots: i64,
    /// Fixed-spread baseline: inventory limit in lots.
    pub fixed_maximum_inventory_lots: i64,
    /// Accounting block (receive clock).
    pub block_ms: u64,
    pub bootstrap: usize,
    pub bootstrap_block_lengths: Vec<usize>,
    pub seed: u64,
    pub queues: Vec<QueueBound>,
    /// Hypothetical, not part of the release: also run the release with
    /// this outage contract (`ModelRelease::recovery`), so that a state
    /// outside the value support withdraws quotes and rewarms instead of
    /// latching a model fault for the rest of the run.
    #[serde(default)]
    pub release_recovery: Option<mm_core::contracts::ModelRecovery>,
    /// Deterministically lose every Nth accepted order receipt in the
    /// production-kernel L3 replay (0 disables fault injection).
    #[serde(default)]
    pub unknown_receipt_every: u64,
    /// Simulated write timeout before the lost receipt becomes UNKNOWN.
    #[serde(default = "default_receipt_timeout_ms")]
    pub receipt_timeout_ms: u64,
}
fn default_receipt_timeout_ms() -> u64 {
    250
}
impl Options {
    pub fn validate(&self) -> Result<()> {
        if !(self.place_latency_ms >= 0.0
            && self.cancel_latency_ms >= 0.0
            && self.report_latency_ms >= 0.0)
            || !(0..=10_000_000).contains(&self.taker_fee_millibp)
            || self.fixed_lots <= 0
            || self.fixed_maximum_inventory_lots < self.fixed_lots
            || self.block_ms == 0
            || self.queues.is_empty()
            || self.bootstrap_block_lengths.is_empty()
            || (self.unknown_receipt_every > 0 && self.receipt_timeout_ms == 0)
        {
            return Err("invalid sim-replay options".into());
        }
        Ok(())
    }
}

fn ms_ns(ms: f64) -> Result<u64> {
    let ns = ms * 1e6;
    if !ms.is_finite() || ms < 0.0 || !ns.is_finite() || ns >= u64::MAX as f64 {
        return Err("simulated latency is outside the nanosecond clock range".into());
    }
    Ok(ns.round() as u64)
}

#[derive(Debug, Clone)]
struct Resting {
    order_id: u64,
    side: i8,
    price: i64,
    total: i64,
    filled: i64,
    ahead: i64,
}
#[derive(Debug, Clone)]
pub enum Arrival {
    Post {
        command_id: u64,
        order_id: u64,
        side: i8,
        price: i64,
        total: i64,
    },
    Cancel {
        command_id: u64,
        order_id: u64,
    },
    Amend {
        command_id: u64,
        order_id: u64,
        price: i64,
        total: i64,
    },
    Reduce {
        command_id: u64,
        side: i8,
        total: i64,
        limit: Option<i64>,
    },
}
#[derive(Debug, Clone)]
pub enum Report {
    Fill {
        order_id: u64,
        trade_id: u64,
        side: i8,
        quantity: i64,
        price: i64,
        fee: i128,
        fee_residual: i128,
    },
    L3Fill {
        order_id: u64,
        trade_id: u64,
        side: i8,
        quantity: i64,
        price: i64,
        order_price: i64,
        order_type: &'static str,
        time_in_force: &'static str,
        reduce_only: bool,
        maker: bool,
        fee: i128,
        fee_residual: i128,
        total: i64,
        cumulative: i64,
        terminal: bool,
    },
    L3OrderUpdate {
        order_id: u64,
        side: i8,
        price: i64,
        total: i64,
        filled: i64,
        status: &'static str,
        execution_type: &'static str,
    },
    Receipt(Receipt),
    Response {
        command_id: u64,
        status: u16,
        body: Vec<u8>,
    },
    /// The venue applied a command but its write response was lost until the
    /// simulated client timeout. Recovery must query authoritative venue
    /// state and feed it through the production Session.
    Timeout {
        command_id: u64,
    },
}

/// The simulated venue and its wealth account.
pub struct Venue {
    pub queue: QueueBound,
    account: Account,
    place_ns: u64,
    cancel_ns: u64,
    report_ns: u64,
    arrivals: BTreeMap<(u64, u64), Arrival>,
    reports: BTreeMap<(u64, u64), Report>,
    resting: Vec<Resting>,
    /// Orders the venue has finished (filled, cancelled, rejected).
    done: BTreeMap<u64, (i64, i64)>,
    seq: u64,
    pub maker_fills: u64,
    pub taker_fills: u64,
    pub volume: i64,
    pub rejected_posts: u64,
}
impl Venue {
    pub fn new(queue: QueueBound, contract: ContractSpec, options: &Options) -> Result<Self> {
        let account = Account::new(
            contract,
            FeeRates {
                maker_millibp: options.maker_fee_millibp,
                taker_millibp: options.taker_fee_millibp,
            },
            0,
        )?;
        Ok(Self {
            queue,
            account,
            place_ns: ms_ns(options.place_latency_ms)?,
            cancel_ns: ms_ns(options.cancel_latency_ms)?,
            report_ns: ms_ns(options.report_latency_ms)?,
            arrivals: BTreeMap::new(),
            reports: BTreeMap::new(),
            resting: vec![],
            done: BTreeMap::new(),
            seq: 0,
            maker_fills: 0,
            taker_fills: 0,
            volume: 0,
            rejected_posts: 0,
        })
    }
    pub fn position(&self) -> i64 {
        self.account.ledger.position
    }
    pub fn cash(&self) -> Result<i128> {
        self.account.economic_cash()
    }
    pub fn fees_fine(&self) -> Result<i128> {
        self.account.fees_fine()
    }
    pub fn next_sequence(&mut self) -> Result<u64> {
        self.seq = self
            .seq
            .checked_add(1)
            .ok_or("simulator sequence overflow")?;
        Ok(self.seq)
    }
    pub fn submit(&mut self, now: u64, arrival: Arrival) -> Result<()> {
        let delay = match arrival {
            Arrival::Cancel { .. } => self.cancel_ns,
            _ => self.place_ns,
        };
        let k = (
            now.checked_add(delay)
                .ok_or("command arrival time overflow")?,
            self.next_sequence()?,
        );
        self.arrivals.insert(k, arrival);
        Ok(())
    }
    fn report(&mut self, at: u64, report: Report) -> Result<()> {
        let k = (
            at.checked_add(self.report_ns)
                .ok_or("report delivery time overflow")?,
            self.next_sequence()?,
        );
        self.reports.insert(k, report);
        Ok(())
    }
    fn book_fill(
        &mut self,
        at: u64,
        order_id: u64,
        side: i8,
        price: i64,
        quantity: i64,
        maker: bool,
    ) -> Result<()> {
        let units = self.account.contract.units();
        if price % units.tick != 0 || quantity % units.lot != 0 {
            return Err("simulated fill is not aligned to contract tick/lot".into());
        }
        let (trade_id, fee, fee_residual) = self.account.fill(
            if side > 0 { Side::Bid } else { Side::Ask },
            price / units.tick,
            quantity / units.lot,
            if maker {
                Liquidity::Maker
            } else {
                Liquidity::Taker
            },
        )?;
        self.volume = self
            .volume
            .checked_add(quantity)
            .ok_or("recorded replay volume overflow")?;
        if maker {
            self.maker_fills = self
                .maker_fills
                .checked_add(1)
                .ok_or("recorded maker fill count overflow")?;
        } else {
            self.taker_fills = self
                .taker_fills
                .checked_add(1)
                .ok_or("recorded taker fill count overflow")?;
        }
        self.report(
            at,
            Report::Fill {
                order_id,
                trade_id,
                side,
                quantity,
                price,
                fee,
                fee_residual,
            },
        )?;
        Ok(())
    }
    pub fn wealth(&self, mid2: Option<i64>) -> Result<Option<i128>> {
        // mid2 = bid + ask (twice the mid), to stay exact.
        let Some(m) = mid2 else { return Ok(None) };
        Ok(Some(
            self.account.economic_cash()?
                + self
                    .account
                    .contract
                    .notional_atoms(i128::from(m), i128::from(self.position()))?
                    / 2,
        ))
    }
    /// Arrivals due by `now`, against `book`.
    pub fn arrive(&mut self, now: u64, book: &mm_core::facts::Book) -> Result<()> {
        while let Some((&(t, s), _)) = self.arrivals.first_key_value() {
            if t > now {
                break;
            }
            let arrival = self.arrivals.remove(&(t, s)).unwrap();
            self.apply_arrival(t, arrival, book)?;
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
        self.report(
            at,
            Report::Receipt(Receipt {
                command_id,
                accepted,
                total,
                filled,
                terminal,
                evidence: format!("sim-replay:{command_id}:{at}"),
            }),
        )
    }
    fn apply_arrival(
        &mut self,
        t: u64,
        arrival: Arrival,
        book: &mm_core::facts::Book,
    ) -> Result<()> {
        let best_bid = book.bids.last_key_value().map(|(p, _)| *p);
        let best_ask = book.asks.first_key_value().map(|(p, _)| *p);
        let valid = book.invalid.is_none();
        match arrival {
            Arrival::Post {
                command_id,
                order_id,
                side,
                price,
                total,
            } => {
                let crosses = !valid
                    || if side > 0 {
                        best_ask.is_none_or(|a| price >= a)
                    } else {
                        best_bid.is_none_or(|b| price <= b)
                    };
                if crosses {
                    self.rejected_posts = self
                        .rejected_posts
                        .checked_add(1)
                        .ok_or("recorded rejected post count overflow")?;
                    self.done.insert(order_id, (total, 0));
                    self.receipt(t, command_id, false, total, 0, true)?;
                    return Ok(());
                }
                let ahead = self.ahead(book, side, price);
                self.resting.push(Resting {
                    order_id,
                    side,
                    price,
                    total,
                    filled: 0,
                    ahead,
                });
                self.receipt(t, command_id, true, total, 0, false)?;
            }
            Arrival::Cancel {
                command_id,
                order_id,
            } => {
                if let Some(i) = self.resting.iter().position(|r| r.order_id == order_id) {
                    let r = self.resting.remove(i);
                    self.done.insert(order_id, (r.total, r.filled));
                    self.receipt(t, command_id, true, r.total, r.filled, true)?;
                } else if let Some(&(total, filled)) = self.done.get(&order_id) {
                    // Already finished: the order status proves it.
                    self.receipt(t, command_id, true, total, filled, true)?;
                } else {
                    self.receipt(t, command_id, false, 0, 0, true)?;
                }
            }
            Arrival::Amend {
                command_id,
                order_id,
                price,
                total,
            } => {
                let ahead_new = |s: &Self, side| s.ahead(book, side, price);
                if let Some(i) = self.resting.iter().position(|r| r.order_id == order_id) {
                    let side = self.resting[i].side;
                    let crosses = if side > 0 {
                        best_ask.is_none_or(|a| price >= a)
                    } else {
                        best_bid.is_none_or(|b| price <= b)
                    };
                    if crosses || total <= self.resting[i].filled {
                        let filled = self.resting[i].filled;
                        let old = self.resting[i].total;
                        self.receipt(t, command_id, false, old, filled, false)?;
                        return Ok(());
                    }
                    let ahead = ahead_new(self, side);
                    let r = &mut self.resting[i];
                    r.price = price;
                    r.total = total;
                    r.ahead = ahead;
                    let filled = r.filled;
                    self.receipt(t, command_id, true, total, filled, false)?;
                } else {
                    let (old, filled) = self.done.get(&order_id).copied().unwrap_or((0, 0));
                    self.receipt(t, command_id, false, old, filled, true)?;
                }
            }
            Arrival::Reduce {
                command_id,
                side,
                total,
                limit,
            } => {
                let mut left = total;
                let mut filled = 0i64;
                if valid {
                    let levels: Vec<(i64, i64)> = if side > 0 {
                        book.asks.iter().map(|(p, q)| (*p, *q)).collect()
                    } else {
                        book.bids.iter().rev().map(|(p, q)| (*p, *q)).collect()
                    };
                    for (p, q) in levels {
                        if left == 0 {
                            break;
                        }
                        if limit.is_some_and(|l| if side > 0 { p > l } else { p < l }) {
                            break;
                        }
                        let take = left.min(q);
                        self.book_fill(t, command_id, side, p, take, false)?;
                        left -= take;
                        filled = filled
                            .checked_add(take)
                            .ok_or("recorded taker fill quantity overflow")?;
                    }
                }
                self.receipt(t, command_id, true, total, filled, true)?;
            }
        }
        Ok(())
    }
    fn ahead(&self, book: &mm_core::facts::Book, side: i8, price: i64) -> i64 {
        match self.queue {
            QueueBound::Front => 0,
            QueueBound::Back => {
                let levels = if side > 0 { &book.bids } else { &book.asks };
                levels.get(&price).copied().unwrap_or(0)
            }
        }
    }
    /// A public trade at `price` of `quantity`, aggressor `taker` (+1 buy).
    pub fn trade(&mut self, t: u64, taker: i8, price: i64, quantity: i64) -> Result<()> {
        let mut fills = vec![];
        for r in &mut self.resting {
            if r.side != -taker {
                continue;
            }
            let through = if r.side > 0 {
                price < r.price
            } else {
                price > r.price
            };
            let remaining = r
                .total
                .checked_sub(r.filled)
                .ok_or("recorded resting order quantity underflow")?;
            let q = if through {
                remaining
            } else if price == r.price {
                let avail = quantity.saturating_sub(r.ahead);
                r.ahead = r.ahead.saturating_sub(quantity);
                avail.min(remaining)
            } else {
                0
            };
            if q > 0 {
                r.filled = r
                    .filled
                    .checked_add(q)
                    .ok_or("recorded resting fill quantity overflow")?;
                fills.push((r.order_id, r.side, r.price, q));
            }
        }
        self.finish_fills(t, fills)
    }
    /// The opposite touch at or through a resting price fills it.
    pub fn cross(&mut self, t: u64, book: &mm_core::facts::Book) -> Result<()> {
        if book.invalid.is_some() {
            return Ok(());
        }
        let best_bid = book.bids.last_key_value().map(|(p, _)| *p);
        let best_ask = book.asks.first_key_value().map(|(p, _)| *p);
        let mut fills = vec![];
        for r in &mut self.resting {
            let crossed = if r.side > 0 {
                best_ask.is_some_and(|a| a <= r.price)
            } else {
                best_bid.is_some_and(|b| b >= r.price)
            };
            if crossed {
                let q = r.total - r.filled;
                r.filled = r.total;
                fills.push((r.order_id, r.side, r.price, q));
            }
        }
        self.finish_fills(t, fills)
    }
    fn finish_fills(&mut self, t: u64, fills: Vec<(u64, i8, i64, i64)>) -> Result<()> {
        for (order_id, side, price, q) in fills {
            self.book_fill(t, order_id, side, price, q, true)?;
        }
        let mut i = 0;
        while i < self.resting.len() {
            if self.resting[i].filled >= self.resting[i].total {
                let r = self.resting.remove(i);
                self.done.insert(r.order_id, (r.total, r.filled));
            } else {
                i += 1;
            }
        }
        Ok(())
    }
    /// Reports due by `now`, in order.
    pub fn due(&mut self, now: u64) -> Vec<(u64, Report)> {
        let mut out = vec![];
        while let Some((&(t, s), _)) = self.reports.first_key_value() {
            if t > now {
                break;
            }
            out.push((t, self.reports.remove(&(t, s)).unwrap()));
        }
        out
    }
    pub fn next_event(&self) -> Option<u64> {
        let a = self.arrivals.first_key_value().map(|(k, _)| k.0);
        let r = self.reports.first_key_value().map(|(k, _)| k.0);
        match (a, r) {
            (Some(a), Some(r)) => Some(a.min(r)),
            (a, r) => a.or(r),
        }
    }
}

/// Twice the mid of a valid book.
pub fn mid2(book: &mm_core::facts::Book) -> Option<i64> {
    if book.invalid.is_some() {
        return None;
    }
    let b = book.bids.last_key_value()?.0;
    let a = book.asks.first_key_value()?.0;
    Some(b + a)
}

/// Close `position` by sweeping `book` with the taker fee. Returns `None` when
/// visible depth cannot resolve the full position; never extrapolates missing
/// depth from the last visible price.
pub fn liquidation(
    book: &mm_core::facts::Book,
    contract: &ContractSpec,
    position: i64,
    taker: i64,
) -> Result<Option<i128>> {
    if contract.tick_atoms <= 0 || contract.lot_atoms <= 0 {
        return Err("simulated contract tick and lot must be positive".into());
    }
    contract.multiplier()?;
    if !(0..=10_000_000).contains(&taker) {
        return Err("simulated taker fee is outside the supported domain".into());
    }
    if position == 0 {
        return Ok(Some(0));
    }
    if position % contract.lot_atoms != 0 {
        return Err("simulated position is not aligned to contract lot".into());
    }
    let side = if position > 0 { -1i8 } else { 1 };
    let levels: Vec<(i64, i64)> = if side > 0 {
        book.asks.iter().map(|(p, q)| (*p, *q)).collect()
    } else {
        book.bids.iter().rev().map(|(p, q)| (*p, *q)).collect()
    };
    let mut left = position
        .checked_abs()
        .ok_or("simulated position magnitude overflow")?;
    let mut cash = 0i128;
    for (p, q) in levels {
        let take = left.min(q);
        if p % contract.tick_atoms != 0 || take % contract.lot_atoms != 0 {
            return Err("book depth is not aligned to contract tick/lot".into());
        }
        let ticks = p / contract.tick_atoms;
        let lots = take / contract.lot_atoms;
        let notional = contract.notional(ticks, lots)?;
        let (fee, residual) = rate_amount(notional, taker, contract.money_decimals)?;
        let rounded_fee = if residual > 0 { fee + 1 } else { fee };
        let proceeds = i128::from(-side)
            .checked_mul(notional)
            .and_then(|value| value.checked_sub(rounded_fee))
            .ok_or("simulated close proceeds overflow")?;
        cash = cash
            .checked_add(proceeds)
            .ok_or("simulated close cash overflow")?;
        left -= take;
        if left == 0 {
            return Ok(Some(cash));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn book() -> mm_core::facts::Book {
        let units = mm_core::Units {
            price_decimals: 4,
            quantity_decimals: 2,
            tick: 100,
            lot: 1,
        };
        let mut b = mm_core::facts::Book::new(units, 1000).unwrap();
        let level = |price, quantity| mm_core::facts::Level { price, quantity };
        b.snapshot(&mm_core::facts::Snapshot {
            epoch: 1,
            sequence: 1,
            receive_ns: 1,
            bids: vec![level(9_900, 500)],
            asks: vec![level(10_000, 500)],
            coverage: mm_core::facts::Coverage {
                bid_floor: 9_000,
                ask_ceiling: 11_000,
            },
        })
        .unwrap();
        b
    }
    fn options() -> Options {
        Options {
            place_latency_ms: 1.0,
            cancel_latency_ms: 1.0,
            report_latency_ms: 1.0,
            maker_fee_millibp: 0,
            taker_fee_millibp: 4000,
            fixed_lots: 1,
            fixed_maximum_inventory_lots: 1,
            block_ms: 1000,
            bootstrap: 100,
            bootstrap_block_lengths: vec![1],
            seed: 1,
            queues: vec![QueueBound::Front],
            release_recovery: None,
            unknown_receipt_every: 0,
            receipt_timeout_ms: 250,
        }
    }
    fn venue(queue: QueueBound) -> Venue {
        Venue::new(
            queue,
            ContractSpec {
                symbol: "TEST".into(),
                price_decimals: 4,
                quantity_decimals: 2,
                tick_atoms: 100,
                lot_atoms: 1,
                money_decimals: 6,
                multiplier_numerator: 1,
                multiplier_denominator: 1,
            },
            &options(),
        )
        .unwrap()
    }
    const MS: u64 = 1_000_000;
    fn post(v: &mut Venue, b: &mm_core::facts::Book, side: i8, price: i64) {
        v.submit(
            0,
            Arrival::Post {
                command_id: 1,
                order_id: 1,
                side,
                price,
                total: 2,
            },
        )
        .unwrap();
        v.arrive(MS, b).unwrap();
    }

    // Front fills on the first touching trade; back waits for the visible
    // 500 ahead; a trade through the price fills whole either way.
    #[test]
    fn the_queue_bounds_bracket_the_fill() {
        let b = book();
        let (mut front, mut back) = (venue(QueueBound::Front), venue(QueueBound::Back));
        for v in [&mut front, &mut back] {
            post(v, &b, 1, 9_900);
            v.trade(2 * MS, -1, 9_900, 300).unwrap();
        }
        assert_eq!(front.position(), 2);
        assert_eq!(back.position(), 0);
        back.trade(3 * MS, -1, 9_900, 201).unwrap();
        assert_eq!(back.position(), 1, "200 left ahead, 1 of 201 reaches us");
        back.trade(4 * MS, -1, 9_800, 1).unwrap();
        assert_eq!(back.position(), 2, "a trade through fills the rest");
        assert_eq!(back.cash().unwrap(), -2 * 9_900);
        // Reports reach the strategy one report latency later, in order.
        let due = back.due(10 * MS);
        assert!(matches!(due[0].1, Report::Receipt(ref r) if r.accepted && !r.terminal));
        assert_eq!(due.len(), 3);
    }

    // A fill before the cancel reaches the venue still counts; a cross on
    // arrival is rejected (post-only).
    #[test]
    fn a_cancel_in_flight_still_fills_and_a_crossing_post_is_rejected() {
        let b = book();
        let mut v = venue(QueueBound::Front);
        post(&mut v, &b, -1, 10_000);
        v.submit(
            MS,
            Arrival::Cancel {
                command_id: 2,
                order_id: 1,
            },
        )
        .unwrap();
        v.trade(MS + MS / 2, 1, 10_000, 5).unwrap();
        v.arrive(3 * MS, &b).unwrap();
        assert_eq!(v.position(), -2);
        let due = v.due(10 * MS);
        let Report::Receipt(cancel) = &due.last().unwrap().1 else {
            panic!()
        };
        assert!(cancel.terminal && cancel.filled == 2);
        let mut w = venue(QueueBound::Front);
        post(&mut w, &b, 1, 10_000);
        assert_eq!(w.rejected_posts, 1);
    }

    // The close sweeps the book with the taker fee.
    #[test]
    fn the_close_pays_the_spread_and_the_taker_fee() {
        let contract = ContractSpec {
            symbol: "TEST".into(),
            price_decimals: 4,
            quantity_decimals: 2,
            tick_atoms: 100,
            lot_atoms: 1,
            money_decimals: 6,
            multiplier_numerator: 1,
            multiplier_denominator: 1,
        };
        let cash = liquidation(&book(), &contract, 2, 4000).unwrap();
        assert!(cash.is_some());
        // 2 x 9900 received, fee ceil(19800 * 4000 / 1e7) = 8.
        assert_eq!(cash, Some(19_800 - 8));
    }
}
